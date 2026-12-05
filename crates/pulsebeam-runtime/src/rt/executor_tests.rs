#![allow(clippy::unwrap_used, clippy::panic)]

use super::super::managed::Transferable;

use super::super::{ManagedIo, PortTicket, ResidentReceiver, RunnableIo, RunnablePorts};
use super::*;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

async fn test_worker(
    worker: usize,
    commands: LaneRx<Command>,
    events: pulsebeam_queue::Sender<Event>,
    shutdown: CancellationToken,
) -> io::Result<()> {
    let (_, pinned) = reserved_lane(NonZeroUsize::MIN);
    let (occupancy, _) = watch::channel(WorkerOccupancy::default());
    tokio::task::LocalSet::new()
        .run_until(worker_loop(
            worker, commands, pinned, events, occupancy, shutdown,
        ))
        .await
}

struct AttachFault {
    task: RunnableTask<FencedProbe>,
    fail_detach: bool,
    fail_activations: usize,
}

impl Future for AttachFault {
    type Output = io::Result<()>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        Pin::new(&mut self.get_mut().task).poll(cx)
    }
}

impl Transferable for AttachFault {
    fn take_completion(self: Pin<&mut Self>) -> Option<oneshot::Sender<io::Result<()>>> {
        Pin::new(&mut self.get_mut().task).take_completion()
    }

    fn poll_move(
        mut self: Pin<&mut Self>,
        stamp: MoveStamp,
        cx: &Context<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.task).poll_move(stamp, cx)
    }

    fn abort_move(mut self: Pin<&mut Self>, stamp: MoveStamp) -> io::Result<()> {
        Pin::new(&mut self.task).abort_move(stamp)
    }

    fn resume_move(mut self: Pin<&mut Self>, stamp: MoveStamp) -> io::Result<()> {
        Pin::new(&mut self.task).resume_move(stamp)
    }

    fn detach(mut self: Pin<&mut Self>) -> io::Result<()> {
        if std::mem::take(&mut self.fail_detach) {
            return Err(io::Error::other("injected detach failure"));
        }
        Pin::new(&mut self.task).detach()
    }

    fn attach(mut self: Pin<&mut Self>) -> io::Result<()> {
        if self.fail_activations > 0 {
            self.fail_activations -= 1;
            return Err(io::Error::other("injected registration failure"));
        }
        Pin::new(&mut self.task).attach()
    }

    fn record_busy(self: Pin<&mut Self>, elapsed: Duration) {
        Pin::new(&mut self.get_mut().task).record_busy(elapsed);
    }

    fn busy(&self) -> Duration {
        self.task.busy()
    }

    fn scheduling_wait(&self) -> Duration {
        self.task.scheduling_wait()
    }
}

struct Probe {
    inbox: mpsc::Receiver<u32>,
    observed: mpsc::UnboundedSender<(usize, u32)>,
    dropped: Arc<AtomicUsize>,
    deadline: Instant,
    timer_fired: bool,
}

impl Drop for Probe {
    fn drop(&mut self) {
        self.dropped.fetch_add(1, Ordering::SeqCst);
    }
}

impl Probe {
    fn poll(
        &mut self,
        cx: &mut Context<'_>,
        mut deadline: impl FnMut(&mut Context<'_>, Instant) -> Poll<()>,
    ) -> Poll<io::Result<()>> {
        let address = std::ptr::from_ref(self).addr();
        if let Poll::Ready(Some(value)) = self.inbox.poll_recv(cx) {
            let _ = self.observed.send((address, value));
            cx.waker().wake_by_ref();
        }
        if !self.timer_fired && deadline(cx, self.deadline).is_ready() {
            self.timer_fired = true;
            let _ = self.observed.send((address, 99));
        }
        Poll::Pending
    }
}

impl Service for Probe {
    fn poll_service(&mut self, io: &mut ManagedIo, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.poll(cx, |cx, deadline| io.poll_deadline(cx, Some(deadline)))
    }
}

impl RunnableService for Probe {
    fn poll_runnable(&mut self, io: &mut RunnableIo, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.poll(cx, |cx, deadline| io.poll_deadline(cx, Some(deadline)))
    }
}

struct FencedProbe {
    probe: Probe,
    ports: RunnablePorts,
    reliable: Option<ResidentReceiver<oneshot::Sender<PortTicket>>>,
    consumed: u64,
}

impl RunnableService for FencedProbe {
    fn resident_ports(&self) -> Option<RunnablePorts> {
        Some(self.ports.clone())
    }

    fn poll_runnable(&mut self, io: &mut RunnableIo, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if let Some(inbox) = &mut self.reliable
            && std::pin::pin!(inbox.readable()).poll(cx).is_ready()
            && let Ok(entry) = inbox.try_recv()
        {
            let (reply, ticket) = entry.into_parts();
            self.consumed += 1;
            assert_eq!(self.consumed, ticket.sequence());
            assert!(reply.send(ticket).is_ok());
            cx.waker().wake_by_ref();
        }
        self.probe.poll_runnable(io, cx)
    }
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn same_runnable_drains_registered_ports_and_resumes_input_and_timer_after_transit() {
    let shutdown = CancellationToken::new();
    let (events, mut completed) = pulsebeam_queue::bounded(NonZeroUsize::new(64).unwrap());
    let (source, source_rx) = reserved_lane(NonZeroUsize::new(8).unwrap());
    let (destination, mut destination_rx) = reserved_lane(NonZeroUsize::new(8).unwrap());
    let (pinned, pinned_rx) = reserved_lane(NonZeroUsize::MIN);
    let source_task = tokio::task::spawn_local(worker_loop(
        0,
        source_rx,
        pinned_rx,
        events.clone(),
        watch::channel(WorkerOccupancy::default()).0,
        shutdown.clone(),
    ));
    let source_slots = Arc::new(Semaphore::new(2));
    let dest_slots = Arc::new(Semaphore::new(2));
    let dropped = Arc::new(AtomicUsize::new(0));
    let (send, inbox) = mpsc::channel(1);
    let (observed, mut reports) = mpsc::unbounded_channel();
    let drop_counter = dropped.clone();
    let deadline = Instant::now() + MOVE_DRAIN_LIMIT + Duration::from_secs(1);
    let (ready, started) = oneshot::channel();
    let ports = RunnablePorts::new(NonZeroUsize::new(3).unwrap());
    let (reliable, receive) = ports.mailbox(NonZeroUsize::MIN).unwrap();
    let owner_ports = ports.clone();
    source
        .send(Command::Start {
            id: 7,
            slot: source_slots.clone().try_acquire_owned().unwrap(),
            ready,
            factory: Box::new(move || {
                let probe = Probe {
                    inbox,
                    observed,
                    dropped: drop_counter,
                    deadline,
                    timer_fired: false,
                };
                let (task, _) = RunnableTask::new(FencedProbe {
                    probe,
                    ports: owner_ports,
                    reliable: Some(receive),
                    consumed: 0,
                });
                Ok(Box::pin(task))
            }),
        })
        .await
        .unwrap();
    // Hold coordinator commands at the delivery boundary, without manufacturing attempts.
    let (src, mut src_rx) = reserved_lane(CONTROL_LANE);
    let (dst, mut dst_rx) = reserved_lane(CONTROL_LANE);
    let (control_events, receiver) = pulsebeam_queue::bounded(CONTROL_LANE);
    let (observations, observed) = watch::channel(None);
    let (requests, relocations) = mpsc::channel(1);
    let handle = MigrationHandle { requests, observed };
    let coordinator_stop = CancellationToken::new();
    let coordinator = tokio::spawn(coordinate_execution(
        vec![src.clone(), dst.clone()],
        vec![source_slots.clone(), dest_slots.clone()],
        receiver,
        relocations,
        observations,
        coordinator_stop.clone(),
    ));
    control_events
        .send(completed.recv().await.unwrap())
        .await
        .unwrap();
    started.await.unwrap().unwrap();
    send.send(1).await.unwrap();
    let (address, value) = reports.recv().await.unwrap();
    assert_eq!(value, 1);
    let (blocked, blocked_receiver) = reserved_lane(NonZeroUsize::new(1).unwrap());
    blocked.try_send(Command::Snapshot(0)).unwrap();
    let commands = [source.clone(), blocked.clone()];
    let slots = [source_slots.clone(), dest_slots.clone()];
    let stamp = MoveStamp {
        id: 7,
        source: 0,
        destination: 1,
        previous: 0,
        generation: 1,
        attempt: 1,
    };
    assert!(request_move(stamp, &commands, &slots).is_err());
    drop(blocked_receiver);
    assert!(request_move(stamp, &commands, &slots).is_err());
    send.send(8).await.unwrap();
    assert_eq!(reports.recv().await.unwrap(), (address, 8));
    assert_eq!(dest_slots.available_permits(), 2);
    // Request an idle source, then leave input queued while ownership is in transit.
    let mut producer = ports.register(NonZeroUsize::new(3).unwrap()).unwrap();
    let first = producer.admit().unwrap();
    let second = producer.admit().unwrap();
    assert_eq!((first.sequence(), second.sequence()), (1, 2));
    async fn next_move(src: &mut LaneRx<Command>, dst: &mut LaneRx<Command>) -> MoveRequest {
        loop {
            match src.recv().await.unwrap() {
                Command::Move(request) => return request,
                Command::Snapshot(epoch) => assert!(matches!(
                    dst.recv().await, Some(Command::Snapshot(other)) if other == epoch
                )),
                _ => panic!("unexpected source command"),
            }
        }
    }
    let (reply, received) = oneshot::channel();
    assert!(reliable.try_send(reply).is_ok());
    let drained = received.await.unwrap();
    assert_eq!(drained.sequence(), 1);
    let migration = handle.try_move_service(7, 1).unwrap();
    let first_move = next_move(&mut src_rx, &mut dst_rx).await;
    let original = first_move.stamp;
    source.send(Command::Move(first_move)).await.unwrap();
    tokio::time::sleep(Duration::from_millis(1)).await;
    drop(drained);
    assert!(ports.register(NonZeroUsize::MIN).is_err());
    tokio::time::advance(MOVE_DRAIN_LIMIT).await;
    let rejected = completed.recv().await.unwrap();
    assert!(matches!(rejected, Event::Rejected(s, 0) if matches_move(s, original)));
    assert!(dst_rx.try_recv().is_err());
    control_events.send(rejected).await.unwrap();
    assert!(migration.wait().await.is_err());
    assert_eq!(dest_slots.available_permits(), 2);
    let third = producer.admit().unwrap();
    assert_eq!(third.sequence(), 3);
    drop(third);
    send.send(9).await.unwrap();
    assert_eq!(reports.recv().await.unwrap(), (address, 9));

    let mut retry = handle.try_move_service(7, 1).unwrap();
    let request = next_move(&mut src_rx, &mut dst_rx).await;
    let stamp = request.stamp;
    assert!(stamp.attempt > original.attempt);
    assert_eq!(
        (
            stamp.id,
            stamp.source,
            stamp.destination,
            stamp.previous,
            stamp.generation
        ),
        (
            original.id,
            original.source,
            original.destination,
            original.previous,
            original.generation
        )
    );
    source.send(Command::Move(request)).await.unwrap();
    let commands = [source.clone(), destination.clone()];
    request_move(stamp, &commands, &slots).unwrap();
    tokio::time::sleep(Duration::from_millis(1)).await;
    assert!(ports.register(NonZeroUsize::MIN).is_err());
    assert_eq!(
        producer.admit().err().unwrap().kind(),
        io::ErrorKind::WouldBlock
    );
    drop(producer);
    drop(second);
    let (reply, mut staged) = oneshot::channel();
    assert!(reliable.try_send(reply).is_ok());
    tokio::time::sleep(Duration::from_millis(1)).await;
    assert!(destination_rx.try_recv().is_err());
    for _ in 0..2 {
        control_events
            .send(Event::Prepared(
                original,
                1,
                dst.try_reserve_owned().unwrap(),
            ))
            .await
            .unwrap();
    }
    control_events
        .send(Event::Moved(original, 1))
        .await
        .unwrap();
    // The sibling's real startup acknowledgment is a FIFO barrier for the stale events.
    let (ready, sibling_started) = oneshot::channel();
    let (polled, sibling_polled) = oneshot::channel();
    pinned
        .send(PinnedStart {
            id: 8,
            service_type: "fixture",
            ready,
            slot: Arc::new(Semaphore::new(1)).try_acquire_owned().unwrap(),
            factory: Box::new(move |_| {
                Ok(Box::pin(async move {
                    polled.send(()).unwrap();
                    std::future::pending().await
                }))
            }),
        })
        .await
        .unwrap();
    control_events
        .send(completed.recv().await.unwrap())
        .await
        .unwrap();
    sibling_started.await.unwrap().unwrap();
    sibling_polled.await.unwrap();
    assert!(!retry.try_complete().unwrap());
    assert!(matches!(
        staged.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
    assert!(dst_rx.try_recv().is_err());
    assert_eq!(source_slots.available_permits(), 1);
    drop(first);
    let handoff = dst_rx.recv().await.unwrap();
    assert!(matches!(handoff, Command::Arrive(_)));
    send.try_send(2).unwrap();
    assert!(matches!(
        send.try_send(3),
        Err(mpsc::error::TrySendError::Full(3))
    ));
    tokio::time::advance(Duration::from_secs(2)).await;
    assert!(reports.try_recv().is_err());
    destination.send(handoff).await.unwrap();
    let destination_task =
        tokio::task::spawn_local(test_worker(1, destination_rx, events, shutdown.clone()));
    let Some(Event::Prepared(prepared, 1, commit)) = completed.recv().await else {
        panic!("missing prepared migration");
    };
    assert!(matches_move(stamp, prepared));
    assert!(reports.try_recv().is_err());
    assert!(ports.register(NonZeroUsize::MIN).is_err());
    // Preparation has relinquished the reserved source return path.
    let credits: Vec<_> = (0..CONTROL_LANE.get())
        .map(|_| src.try_reserve_owned().unwrap())
        .collect();
    drop(credits);
    control_events
        .send(Event::Prepared(prepared, 1, commit))
        .await
        .unwrap();
    let commit = dst_rx.recv().await.unwrap();
    assert!(matches!(commit, Command::Commit(s) if matches_move(s, stamp)));
    destination.send(commit).await.unwrap();
    let moved = completed.recv().await.unwrap();
    assert!(matches!(moved, Event::Moved(s, 1) if matches_move(s, stamp)));
    control_events.send(moved).await.unwrap();
    retry.wait().await.unwrap();
    let delivered = staged.await.unwrap();
    assert_eq!(delivered.sequence(), 2);
    drop(delivered);
    assert_eq!(
        handle.move_service(8, 1).await.unwrap_err().kind(),
        io::ErrorKind::Unsupported
    );
    coordinator_stop.cancel();
    coordinator.await.unwrap().unwrap();
    assert!(ports.register(NonZeroUsize::MIN).is_ok());
    assert_eq!(reports.recv().await.unwrap(), (address, 2));
    assert_eq!(reports.recv().await.unwrap(), (address, 99));
    assert_eq!(dropped.load(Ordering::SeqCst), 0);
    assert_eq!(source_slots.available_permits(), 2);
    let stale = MoveStamp {
        source: 1,
        destination: 0,
        attempt: 3,
        ..stamp
    };
    request_move(stale, &commands, &slots).unwrap();
    assert!(
        matches!(completed.recv().await, Some(Event::Rejected(rejected, 1)) if matches_move(rejected, stale))
    );
    send.send(3).await.unwrap();
    assert_eq!(reports.recv().await.unwrap(), (address, 3));
    assert_eq!(source_slots.available_permits(), 2);
    destination.send(Command::Snapshot(2)).await.unwrap();
    let Some(Event::Snapshot(snapshot)) = completed.recv().await else {
        panic!("missing post-handoff observation");
    };
    assert!(
        snapshot
            .services
            .first()
            .is_some_and(|service| service.id == 7
                && service.generation == 1
                && service.at == Instant::now())
    );
    shutdown.cancel();
    source_task.await.unwrap().unwrap();
    destination_task.await.unwrap().unwrap();
    assert_eq!(reports.recv().await, None);
    assert_eq!(dropped.load(Ordering::SeqCst), 1);
    assert_eq!(dest_slots.available_permits(), 2);
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn closed_and_stale_requests_leave_exclusive_source_ownership() {
    let shutdown = CancellationToken::new();
    let (events, mut completed) = pulsebeam_queue::bounded(NonZeroUsize::new(8).unwrap());
    let (source, receiver) = reserved_lane(NonZeroUsize::new(8).unwrap());
    let worker = tokio::task::spawn_local(test_worker(0, receiver, events, shutdown.clone()));
    let slots = Arc::new(Semaphore::new(2));
    let (dest, dest_receiver) = reserved_lane(NonZeroUsize::new(2).unwrap());
    let stamp = MoveStamp {
        id: 100,
        source: 0,
        destination: 1,
        previous: 1,
        generation: 2,
        attempt: 1,
    };
    request_move(
        stamp,
        &[source, dest.clone()],
        &[slots.clone(), slots.clone()],
    )
    .unwrap();
    assert!(
        matches!(completed.recv().await, Some(Event::Rejected(rejected, 0)) if matches_move(rejected, stamp))
    );
    drop(dest_receiver);
    assert!(dest.try_reserve_owned().is_err());
    assert_eq!(slots.available_permits(), 2);
    shutdown.cancel();
    worker.await.unwrap().unwrap();
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn failed_handoffs_restore_the_source_or_fail_the_node_and_drop_once() {
    for (fail_detach, fail_activations, fatal) in
        [(true, 0, false), (false, 1, false), (false, 2, true)]
    {
        let shutdown = CancellationToken::new();
        let (events, mut completed) = pulsebeam_queue::bounded(NonZeroUsize::new(8).unwrap());
        let (source, source_rx) = reserved_lane(NonZeroUsize::new(8).unwrap());
        let (destination, destination_rx) = reserved_lane(NonZeroUsize::new(8).unwrap());
        let source_task =
            tokio::task::spawn_local(test_worker(0, source_rx, events.clone(), shutdown.clone()));
        let dest_task =
            tokio::task::spawn_local(test_worker(1, destination_rx, events, shutdown.clone()));
        let source_slots = Arc::new(Semaphore::new(2));
        let dest_slots = Arc::new(Semaphore::new(2));
        let dropped = Arc::new(AtomicUsize::new(0));
        let (send, inbox) = mpsc::channel(8);
        let (observed, mut reports) = mpsc::unbounded_channel();
        let drop_counter = dropped.clone();
        let deadline = Instant::now() + Duration::from_secs(3600);
        let (ready, started) = oneshot::channel();
        let (join_tx, join_rx) = oneshot::channel();
        let ports = RunnablePorts::new(NonZeroUsize::new(2).unwrap());
        let owner_ports = ports.clone();
        source
            .send(Command::Start {
                id: 0,
                ready,
                slot: source_slots.clone().try_acquire_owned().unwrap(),
                factory: Box::new(move || {
                    let (task, join) = RunnableTask::new(FencedProbe {
                        probe: Probe {
                            inbox,
                            observed,
                            dropped: drop_counter,
                            deadline,
                            timer_fired: false,
                        },
                        ports: owner_ports,
                        reliable: None,
                        consumed: 0,
                    });
                    let _ = join_tx.send(join);
                    Ok(Box::pin(AttachFault {
                        task,
                        fail_detach,
                        fail_activations,
                    }))
                }),
            })
            .await
            .unwrap();
        acknowledge_started(&mut completed, 0).await;
        started.await.unwrap().unwrap();
        send.send(1).await.unwrap();
        let (address, _) = reports.recv().await.unwrap();
        let stamp = MoveStamp {
            id: 0,
            source: 0,
            destination: 1,
            previous: 0,
            generation: 1,
            attempt: 1,
        };
        request_move(
            stamp,
            &[source.clone(), destination.clone()],
            &[source_slots.clone(), dest_slots.clone()],
        )
        .unwrap();
        if fatal {
            let error = join_rx.await.unwrap().join().await.unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("registration and rollback failed")
            );
            assert_eq!(dropped.load(Ordering::SeqCst), 1);
            shutdown.cancelled().await;
        } else {
            assert!(
                matches!(completed.recv().await, Some(Event::Rejected(rejected, 0)) if matches_move(rejected, stamp))
            );
            source.send(Command::Snapshot(1)).await.unwrap();
            let Some(Event::Snapshot(snapshot)) = completed.recv().await else {
                panic!("missing restored residence")
            };
            assert_eq!(snapshot.services[0].generation, stamp.previous);
            assert!(!shutdown.is_cancelled());
            send.send(2).await.unwrap();
            assert_eq!(reports.recv().await.unwrap(), (address, 2));
            assert_eq!(dest_slots.available_permits(), 2);

            let mut writer = ports.register(NonZeroUsize::MIN).unwrap();
            let unsettled = writer.admit().unwrap();
            let retry = MoveStamp {
                attempt: 2,
                ..stamp
            };
            request_move(
                retry,
                &[source.clone(), destination.clone()],
                &[source_slots.clone(), dest_slots.clone()],
            )
            .unwrap();
            tokio::time::sleep(Duration::from_millis(1)).await;
            destination.send(Command::Commit(stamp)).await.unwrap();
            destination.send(Command::Snapshot(2)).await.unwrap();
            let Some(Event::Snapshot(snapshot)) = completed.recv().await else {
                panic!("stale commit changed ownership while the writer was blocked");
            };
            assert!(snapshot.services.is_empty());
            assert!(ports.register(NonZeroUsize::MIN).is_err());
            drop(unsettled);
            let Some(Event::Prepared(prepared, 1, commit)) = completed.recv().await else {
                panic!("retry did not prepare after the writer drained");
            };
            assert!(matches_move(prepared, retry));
            destination.send(Command::Commit(stamp)).await.unwrap();
            commit.send(Command::Commit(prepared)).unwrap();
            assert!(
                matches!(completed.recv().await, Some(Event::Moved(moved, 1)) if matches_move(moved, retry))
            );
            send.send(3).await.unwrap();
            assert_eq!(reports.recv().await.unwrap(), (address, 3));
        }
        shutdown.cancel();
        assert_eq!(source_task.await.unwrap().is_err(), fatal);
        dest_task.await.unwrap().unwrap();
        assert_eq!(dropped.load(Ordering::SeqCst), 1);
        assert_eq!(source_slots.available_permits(), 2);
        assert_eq!(dest_slots.available_permits(), 2);
    }
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn shutdown_drains_a_queued_handoff_without_polling_or_duplicate_drop() {
    let shutdown = CancellationToken::new();
    let (events, mut completed) = pulsebeam_queue::bounded(NonZeroUsize::new(8).unwrap());
    let (source, source_rx) = reserved_lane(NonZeroUsize::new(8).unwrap());
    let (destination, mut destination_rx) = reserved_lane(NonZeroUsize::new(8).unwrap());
    let source_task =
        tokio::task::spawn_local(test_worker(0, source_rx, events.clone(), shutdown.clone()));
    let slots = Arc::new(Semaphore::new(4));
    let dropped = Arc::new(AtomicUsize::new(0));
    let (send, inbox) = mpsc::channel(8);
    let (observed, mut reports) = mpsc::unbounded_channel();
    let drop_counter = dropped.clone();
    let deadline = Instant::now() + Duration::from_secs(3600);
    let (ready, started) = oneshot::channel();
    let (receipt, join) = oneshot::channel();
    source
        .send(Command::Start {
            id: 0,
            ready,
            slot: slots.clone().try_acquire_owned().unwrap(),
            factory: Box::new(move || {
                let (task, joined) = RunnableTask::new(Probe {
                    inbox,
                    observed,
                    dropped: drop_counter,
                    deadline,
                    timer_fired: false,
                });
                receipt.send(joined).unwrap();
                Ok(Box::pin(task))
            }),
        })
        .await
        .unwrap();
    acknowledge_started(&mut completed, 0).await;
    started.await.unwrap().unwrap();
    send.send(1).await.unwrap();
    reports.recv().await.unwrap();
    let stamp = MoveStamp {
        id: 0,
        source: 0,
        destination: 1,
        previous: 0,
        generation: 1,
        attempt: 1,
    };
    request_move(
        stamp,
        &[source, destination.clone()],
        &[slots.clone(), slots.clone()],
    )
    .unwrap();
    let arrival = destination_rx.recv().await.unwrap();
    assert!(matches!(arrival, Command::Arrive(_)));
    assert_eq!(dropped.load(Ordering::SeqCst), 0);
    destination.send(arrival).await.unwrap();
    send.try_send(2).unwrap();
    shutdown.cancel();
    let dest_task = tokio::task::spawn_local(test_worker(1, destination_rx, events, shutdown));
    source_task.await.unwrap().unwrap();
    dest_task.await.unwrap().unwrap();
    assert_eq!(dropped.load(Ordering::SeqCst), 1);
    assert_eq!(slots.available_permits(), 4);
    assert_eq!(
        join.await.unwrap().join().await.unwrap_err().kind(),
        io::ErrorKind::Interrupted
    );
    assert!(reports.recv().await.is_none());
}

struct Hot {
    id: usize,
    observed: mpsc::UnboundedSender<(usize, bool)>,
    first: bool,
    timer: bool,
    deadline: Instant,
}

impl RunnableService for Hot {
    fn poll_runnable(&mut self, io: &mut RunnableIo, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if std::mem::take(&mut self.first) {
            let _ = self.observed.send((self.id, false));
        }
        if !self.timer && io.poll_deadline(cx, Some(self.deadline)).is_ready() {
            self.timer = true;
            let _ = self.observed.send((self.id, true));
        }
        io.yield_after_tick(cx);
        Poll::Pending
    }
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn continuously_ready_services_share_a_worker_and_keep_timers_and_control_live() {
    let shutdown = CancellationToken::new();
    let (events, mut snapshots) = pulsebeam_queue::bounded(NonZeroUsize::new(8).unwrap());
    let (commands, receiver) = reserved_lane(NonZeroUsize::new(8).unwrap());
    let worker = tokio::task::spawn_local(test_worker(0, receiver, events, shutdown.clone()));
    let (observed, mut reports) = mpsc::unbounded_channel();
    let slots = Arc::new(Semaphore::new(2));
    for id in 0..2 {
        let observed = observed.clone();
        let deadline = Instant::now() + Duration::from_secs(1);
        let (ready, started) = oneshot::channel();
        commands
            .send(Command::Start {
                id,
                ready,
                slot: slots.clone().try_acquire_owned().unwrap(),
                factory: Box::new(move || {
                    let (task, _) = RunnableTask::new(Hot {
                        id,
                        observed,
                        first: true,
                        timer: false,
                        deadline,
                    });
                    Ok(Box::pin(task))
                }),
            })
            .await
            .unwrap();
        acknowledge_started(&mut snapshots, id).await;
        started.await.unwrap().unwrap();
    }
    let mut serviced = std::collections::HashSet::new();
    for _ in 0..2 {
        serviced.insert(reports.recv().await.unwrap());
    }
    assert_eq!(serviced, [(0, false), (1, false)].into_iter().collect());
    tokio::time::advance(Duration::from_secs(1)).await;
    serviced.clear();
    for _ in 0..2 {
        serviced.insert(reports.recv().await.unwrap());
    }
    assert_eq!(serviced, [(0, true), (1, true)].into_iter().collect());
    commands.send(Command::Snapshot(1)).await.unwrap();
    let Some(Event::Snapshot(snapshot)) = snapshots.recv().await else {
        panic!("missing complete pressure snapshot");
    };
    assert_eq!(snapshot.services.len(), 2);
    assert_eq!(snapshot.epoch, 1);
    assert!(snapshot.scheduling_wait > Duration::ZERO);
    for service in &snapshot.services {
        assert_eq!(service.generation, 0);
        assert!(service.at <= Instant::now());
        assert!(service.scheduling_wait > Duration::ZERO);
    }
    shutdown.cancel();
    worker.await.unwrap().unwrap();
    assert_eq!(slots.available_permits(), 2);
}

async fn acknowledge_started(events: &mut pulsebeam_queue::Receiver<Event>, expected: usize) {
    let Some(Event::Started {
        id,
        worker: 0,
        ready,
        ..
    }) = events.recv().await
    else {
        panic!("missing source installation");
    };
    assert_eq!(id, expected);
    ready.send(Ok(())).unwrap();
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn observations_do_not_move_services_without_an_explicit_request() {
    let shutdown = CancellationToken::new();
    let (source, mut source_rx) = reserved_lane(NonZeroUsize::new(8).unwrap());
    let (destination, mut destination_rx) = reserved_lane(NonZeroUsize::new(8).unwrap());
    let (events, receiver) = pulsebeam_queue::bounded(NonZeroUsize::new(8).unwrap());
    let (observations, observed) = watch::channel(None);
    let (requests, relocations) = mpsc::channel(1);
    let handle = MigrationHandle { requests, observed };
    let control = tokio::spawn(coordinate_execution(
        vec![source, destination.clone()],
        vec![Arc::new(Semaphore::new(4)), Arc::new(Semaphore::new(4))],
        receiver,
        relocations,
        observations,
        shutdown.clone(),
    ));
    let Some(Command::Snapshot(before_start)) = source_rx.recv().await else {
        panic!("missing initial sample");
    };
    assert!(
        matches!(destination_rx.recv().await, Some(Command::Snapshot(epoch)) if epoch == before_start)
    );
    for (id, worker) in [(0, 0), (1, 0), (2, 1)] {
        let (ready, installed) = oneshot::channel();
        events
            .send(Event::Started {
                id,
                worker,
                ready,
                movable: true,
            })
            .await
            .unwrap();
        installed.await.unwrap().unwrap();
    }
    let mut published = handle.observed.clone();
    published.borrow_and_update();
    for round in 1..=5 {
        tokio::time::advance(SAMPLE_INTERVAL).await;
        let Some(Command::Snapshot(epoch)) = source_rx.recv().await else {
            panic!("missing source observation request");
        };
        assert!(
            matches!(destination_rx.recv().await, Some(Command::Snapshot(other)) if other == epoch)
        );
        let sample = |id, busy| ServiceSnapshot {
            id,
            #[cfg(feature = "sim")]
            service_type: "fixture",
            generation: 0,
            at: Instant::now(),
            busy,
            scheduling_wait: Duration::ZERO,
        };
        events
            .send(Event::Snapshot(WorkerSnapshot {
                worker: 0,
                epoch,
                scheduling_wait: Duration::ZERO,
                #[cfg(feature = "sim")]
                pinned: Vec::new(),
                services: vec![
                    sample(0, Duration::from_millis(100 * round)),
                    sample(1, Duration::from_millis(80 * round)),
                ],
            }))
            .await
            .unwrap();
        events
            .send(Event::Snapshot(WorkerSnapshot {
                worker: 1,
                epoch,
                scheduling_wait: Duration::ZERO,
                #[cfg(feature = "sim")]
                pinned: Vec::new(),
                services: vec![sample(2, Duration::from_millis(10 * round))],
            }))
            .await
            .unwrap();
        published.changed().await.unwrap();
        assert!(
            handle
                .with_snapshot(|snapshot| snapshot.is_some_and(|snapshot| snapshot.epoch == epoch))
        );
        assert!(source_rx.try_recv().is_err());
        assert!(destination_rx.try_recv().is_err());
    }
    let mut migration = handle.try_move_service(1, 1).unwrap();
    assert!(!migration.try_complete().unwrap());
    let Some(Command::Move(request)) = source_rx.recv().await else {
        panic!("missing explicit move");
    };
    let stamp = request.stamp;
    assert_eq!(
        (stamp.id, stamp.source, stamp.destination, stamp.generation),
        (1, 0, 1, 1)
    );
    assert!(handle.with_snapshot(|snapshot| snapshot.is_none()));
    drop(request);
    events.send(Event::Rejected(stamp, 0)).await.unwrap();
    assert!(migration.completed.await.unwrap().is_err());

    let mut retry = handle.try_move_service(1, 1).unwrap();
    let Some(Command::Move(request)) = source_rx.recv().await else {
        panic!("missing immediate retry");
    };
    let proposed = request.stamp;
    assert!(proposed.attempt > stamp.attempt);
    assert!(matches_move(
        MoveStamp {
            attempt: proposed.attempt,
            ..stamp
        },
        proposed
    ));
    for (ack, worker) in [(stamp, 1), (proposed, 0)] {
        events
            .send(Event::Prepared(
                ack,
                worker,
                destination.try_reserve_owned().unwrap(),
            ))
            .await
            .unwrap();
    }
    events
        .send(Event::Prepared(proposed, 1, request.outbound.commit))
        .await
        .unwrap();
    assert!(
        matches!(destination_rx.recv().await, Some(Command::Commit(commit)) if matches_move(commit, proposed))
    );
    assert!(destination_rx.try_recv().is_err());
    events.send(Event::Moved(stamp, 1)).await.unwrap();
    events.send(Event::Moved(proposed, 0)).await.unwrap();
    let (ready, installed) = oneshot::channel();
    events
        .send(Event::Started {
            id: 3,
            worker: 0,
            ready,
            movable: false,
        })
        .await
        .unwrap();
    installed.await.unwrap().unwrap();
    assert!(!retry.try_complete().unwrap());
    events.send(Event::Moved(proposed, 1)).await.unwrap();
    retry.completed.await.unwrap().unwrap();
    assert!(handle.with_snapshot(|snapshot| snapshot.is_none()));
    assert_eq!(
        handle.move_service(3, 1).await.unwrap_err().kind(),
        io::ErrorKind::Unsupported
    );
    drop(request.outbound.rollback);
    shutdown.cancel();
    control.await.unwrap().unwrap();
}

#[tokio::test]
async fn cancelled_start_keeps_the_enqueued_identity_reserved() {
    let (commands, _incoming) = reserved_lane(NonZeroUsize::new(2).unwrap());
    let (pinned, mut incoming) = reserved_lane(NonZeroUsize::new(2).unwrap());
    let mut executor = DataExecutor {
        config: ExecutionConfig::new(NonZeroUsize::MIN, NonZeroUsize::MIN),
        started: HashSet::new(),
        next_runnable_id: Arc::new(AtomicUsize::new(FIRST_REGISTERED_ID)),
        control: None,
        occupancies: WorkerOccupancies(Vec::new()),
        workers: vec![Worker {
            control: WorkerControl {
                commands,
                slots: Arc::new(Semaphore::new(2)),
            },
            pinned,
            pinned_slots: Arc::new(Semaphore::new(2)),
            thread: None,
        }],
        local: JoinSet::new(),
        coordinator: None,
        shutdown: CancellationToken::new(),
    };

    let mut launch = Box::pin(executor.spawn_on::<Probe>(0, 0, |_| unreachable!()));
    assert!(matches!(futures::poll!(&mut launch), Poll::Pending));
    drop(launch);
    assert_eq!(
        executor
            .spawn_on::<Probe>(0, 0, |_| unreachable!())
            .await
            .unwrap_err()
            .kind(),
        io::ErrorKind::AlreadyExists
    );
    assert!(matches!(incoming.try_recv(), Ok(PinnedStart { id: 0, .. })));
    assert!(incoming.try_recv().is_err());
}

#[tokio::test]
async fn runnable_admission_bounds_queue_and_slots_and_never_reuses_an_id() {
    let (commands, mut incoming) = reserved_lane(NonZeroUsize::new(1).unwrap());
    let slots = Arc::new(Semaphore::new(2));
    let registrar = RunnableRegistrar {
        workers: Arc::new([WorkerControl {
            commands,
            slots: slots.clone(),
        }]),
        next_id: Arc::new(AtomicUsize::new(usize::MAX - 3)),
        shutdown: CancellationToken::new(),
    };
    let dropped = Arc::new(AtomicUsize::new(0));
    let probe = || Probe {
        inbox: mpsc::channel(1).1,
        observed: mpsc::unbounded_channel().0,
        dropped: dropped.clone(),
        deadline: Instant::now(),
        timer_fired: false,
    };
    let mut first = registrar.try_register_on(0, probe()).unwrap();
    assert_eq!(first.id(), usize::MAX - 3);
    let mut started = Box::pin(first.wait_started());
    assert!(futures::poll!(&mut started).is_pending());
    drop(started);
    let mut retained = Some(probe());
    assert_eq!(
        registrar
            .try_register_on_prepared_with_output(0, || {
                Ok((retained.take().unwrap(), "owner metadata"))
            })
            .unwrap_err()
            .kind(),
        io::ErrorKind::WouldBlock
    );
    assert!(
        retained.is_some(),
        "an occupied mailbox must not take the runnable"
    );
    assert_eq!(slots.available_permits(), 1);
    let Command::Start {
        id,
        factory,
        slot,
        ready,
    } = incoming.try_recv().unwrap()
    else {
        panic!("expected a start after canceling the wait");
    };
    assert_eq!(id, first.id());
    ready.send(Ok(())).unwrap();
    first.wait_started().await.unwrap();

    let clone = registrar.clone();
    let (second, output) = clone
        .try_register_on_prepared_with_output(0, || {
            Ok((retained.take().unwrap(), "owner metadata"))
        })
        .unwrap();
    assert_eq!(output, "owner metadata");
    assert!(retained.is_none());
    assert_eq!(second.id(), usize::MAX - 1);
    let second_command = incoming.try_recv().unwrap();
    assert_eq!(
        registrar.try_register_on(0, probe()).unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    drop((factory, slot, second_command));
    assert_eq!(slots.available_permits(), 2);
    assert_eq!(
        registrar
            .try_register_on(0, probe())
            .unwrap_err()
            .to_string(),
        "runnable service IDs exhausted"
    );
    assert_eq!(slots.available_permits(), 2);
    assert!(incoming.try_recv().is_err());
    assert_eq!(dropped.load(Ordering::SeqCst), 4);
}

#[tokio::test(flavor = "local")]
async fn logical_workers_on_one_thread_have_disjoint_local_slots_and_admission() {
    use super::super::{WorkerSlot, current_worker};
    use std::cell::RefCell;

    struct Idle;
    impl Service for Idle {
        fn poll_service(&mut self, _: &mut ManagedIo, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            assert!(current_worker().is_some());
            Poll::Pending
        }
    }

    type Observation = (usize, usize, std::thread::ThreadId);
    struct LocalProbe {
        input: mpsc::Receiver<bool>,
        output: mpsc::UnboundedSender<Observation>,
    }
    impl RunnableService for LocalProbe {
        fn poll_runnable(
            &mut self,
            _: &mut RunnableIo,
            cx: &mut Context<'_>,
        ) -> Poll<io::Result<()>> {
            match std::task::ready!(self.input.poll_recv(cx)) {
                Some(true) => {
                    let worker = current_worker().expect("local poll scope");
                    let state = WorkerSlot::<usize>::FABRIC.with(|state| {
                        *state += 1;
                        *state
                    })?;
                    self.output
                        .send((worker, state, std::thread::current().id()))
                        .unwrap();
                    cx.waker().wake_by_ref();
                    Poll::Pending
                }
                Some(false) | None => Poll::Ready(Ok(())),
            }
        }
    }

    let config =
        ExecutionConfig::on_current_runtime(NonZeroUsize::new(2).unwrap(), NonZeroUsize::MIN);
    let mut executor = DataExecutor::new(config, CancellationToken::new())
        .await
        .unwrap();
    for worker in 0..2 {
        executor
            .spawn_on(worker, worker, move |startup| {
                assert_eq!(current_worker(), Some(worker));
                startup.register(WorkerSlot::FABRIC, Rc::new(RefCell::new(worker * 10)))?;
                startup.register(WorkerSlot::TX, Rc::new(RefCell::new(0usize)))?;
                Ok(ManagedService::new(Idle))
            })
            .await
            .unwrap();
    }
    let duplicate = executor
        .spawn_on::<Idle>(2, 0, |startup| {
            startup.register(WorkerSlot::FABRIC, Rc::new(RefCell::new(99usize)))?;
            Ok(ManagedService::new(Idle))
        })
        .await
        .unwrap_err();
    assert_eq!(duplicate.kind(), io::ErrorKind::AlreadyExists);
    assert_eq!(current_worker(), None);
    assert!(WorkerSlot::<usize>::FABRIC.with(|_| ()).is_err());

    let registrar = executor.runnable_registrar();
    let migration = executor.migration_handle().unwrap();
    assert_eq!(
        migration.move_service(0, 1).await.unwrap_err().kind(),
        io::ErrorKind::Unsupported
    );
    let probe = || {
        let (send, input) = mpsc::channel(1);
        let (output, recv) = mpsc::unbounded_channel();
        (send, recv, LocalProbe { input, output })
    };
    let (left, mut seen, owner) = probe();
    let mut reservation = Some(registrar.reserve(0).unwrap());
    assert_eq!(
        registrar.reserve(0).unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    let (mut owner, ()) = registrar
        .try_register_reserved(&mut reservation, || Ok((owner, ())))
        .unwrap();
    assert!(reservation.is_none());
    owner.wait_started().await.unwrap();
    let (right, mut other_seen, other) = probe();
    let mut other = registrar.try_register_on(1, other).unwrap();
    other.wait_started().await.unwrap();
    left.send(true).await.unwrap();
    right.send(true).await.unwrap();
    let thread = std::thread::current().id();
    assert_eq!(seen.recv().await, Some((0, 1, thread)));
    assert_eq!(other_seen.recv().await, Some((1, 11, thread)));
    assert_eq!(
        registrar.try_register_on(0, probe().2).unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    assert!(migration.move_service(owner.id(), 1).await.is_err());
    left.send(true).await.unwrap();
    assert_eq!(seen.recv().await, Some((0, 2, thread)));
    right.send(false).await.unwrap();
    other.into_join().join().await.unwrap();
    migration.move_service(owner.id(), 1).await.unwrap();
    left.send(true).await.unwrap();
    assert_eq!(seen.recv().await, Some((1, 12, thread)));
    executor.finish().await.unwrap();
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn occupancy_and_owner_poll_time_survive_move_and_retirement() {
    const PINNED: Duration = Duration::from_millis(2);
    const MOVABLE: Duration = Duration::from_millis(7);

    fn consume_poll_time(duration: Duration, cx: &mut Context<'_>) {
        // Charge virtual wall time inside a poll. `advance` moves the clock
        // synchronously before yielding the test task back to Tokio.
        let _ = std::pin::pin!(tokio::time::advance(duration)).poll(cx);
    }

    struct Pinned(bool);
    impl Service for Pinned {
        fn poll_service(
            &mut self,
            _: &mut ManagedIo,
            cx: &mut Context<'_>,
        ) -> Poll<io::Result<()>> {
            if std::mem::take(&mut self.0) {
                consume_poll_time(PINNED, cx);
            }
            Poll::Pending
        }
    }

    struct Movable(mpsc::Receiver<bool>);
    impl RunnableService for Movable {
        fn poll_runnable(
            &mut self,
            _: &mut RunnableIo,
            cx: &mut Context<'_>,
        ) -> Poll<io::Result<()>> {
            match std::task::ready!(self.0.poll_recv(cx)) {
                Some(keep_running) => {
                    consume_poll_time(MOVABLE, cx);
                    if keep_running {
                        cx.waker().wake_by_ref();
                        Poll::Pending
                    } else {
                        Poll::Ready(Ok(()))
                    }
                }
                None => Poll::Ready(Ok(())),
            }
        }
    }

    async fn observe(
        execution: &mut MigrationHandle,
        id: usize,
        expected: Option<(usize, Duration)>,
    ) {
        tokio::time::timeout(SAMPLE_INTERVAL * 4, async {
            loop {
                execution.observed.changed().await.unwrap();
                if execution.with_snapshot(|snapshot| {
                    snapshot.is_some_and(|snapshot| {
                        snapshot.workers.iter().find_map(|worker| {
                            worker
                                .services
                                .iter()
                                .find(|service| service.id == id)
                                .map(|service| (worker.worker, service.busy))
                        }) == expected
                    })
                }) {
                    break;
                }
            }
        })
        .await
        .unwrap();
    }

    let mut executor = DataExecutor::new(
        ExecutionConfig::on_current_runtime(NonZeroUsize::new(2).unwrap(), NonZeroUsize::MIN),
        CancellationToken::new(),
    )
    .await
    .unwrap();
    let mut execution = executor.migration_handle().unwrap();
    let occupancy = executor.worker_occupancies();
    executor
        .spawn_on(0, 0, |_| Ok(ManagedService::new(Pinned(true))))
        .await
        .unwrap();
    let (send, receive) = mpsc::channel(1);
    let mut owner = executor
        .runnable_registrar()
        .try_register_on(0, Movable(receive))
        .unwrap();
    let id = owner.id();
    owner.wait_started().await.unwrap();
    send.send(true).await.unwrap();
    observe(&mut execution, id, Some((0, MOVABLE))).await;

    execution.move_service(id, 1).await.unwrap();
    send.send(true).await.unwrap();
    observe(&mut execution, id, Some((1, MOVABLE * 2))).await;

    send.send(false).await.unwrap();
    owner.into_join().join().await.unwrap();
    observe(&mut execution, id, None).await;
    let workers: Vec<_> = occupancy.iter().collect();
    assert_eq!(workers[0].busy, PINNED + MOVABLE);
    assert_eq!(workers[1].busy, MOVABLE * 2);
    assert!(workers.iter().all(|worker| worker.idle > Duration::ZERO));
    executor.finish().await.unwrap();
}

#[tokio::test]
async fn repeated_instances_and_failed_service_start_are_joined() {
    {
        let healthy_shutdown = CancellationToken::new();
        let mut healthy = DataExecutor::new(
            ExecutionConfig::new(NonZeroUsize::MIN, NonZeroUsize::MIN),
            healthy_shutdown.clone(),
        )
        .await
        .unwrap();
        let (send, inbox) = mpsc::channel(8);
        let (observed, mut reports) = mpsc::unbounded_channel();
        let dropped = Arc::new(AtomicUsize::new(0));
        let drop_counter = dropped.clone();
        healthy
            .spawn_on(0, 0, move |_| {
                Ok(ManagedService::new(Probe {
                    inbox,
                    observed,
                    dropped: drop_counter,
                    deadline: Instant::now() + Duration::from_secs(3600),
                    timer_fired: false,
                }))
            })
            .await
            .unwrap();
        send.send(1).await.unwrap();
        let (address, value) = reports.recv().await.unwrap();
        assert_eq!(value, 1);
        assert_eq!(
            healthy
                .spawn_on::<Probe>(0, 0, |_| panic!("duplicate launch must not run"))
                .await
                .unwrap_err()
                .kind(),
            io::ErrorKind::AlreadyExists
        );
        assert_eq!(
            healthy
                .spawn_on::<Probe>(2, 1, |_| panic!("invalid worker launch must not run"))
                .await
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
        for _ in 0..2 {
            let shutdown = CancellationToken::new();
            let mut executor = DataExecutor::new(
                ExecutionConfig::new(NonZeroUsize::new(2).unwrap(), NonZeroUsize::MIN),
                shutdown,
            )
            .await
            .unwrap();
            let result = executor
                .spawn_on::<Probe>(0, 0, |_| Err(io::Error::other("failed service startup")))
                .await;
            assert!(result.is_err());
            executor.finish().await.unwrap();
            assert!(!healthy_shutdown.is_cancelled());
            send.send(2).await.unwrap();
            assert_eq!(reports.recv().await.unwrap(), (address, 2));
        }
        healthy.finish().await.unwrap();
        assert_eq!(dropped.load(Ordering::SeqCst), 1);
    }
}
