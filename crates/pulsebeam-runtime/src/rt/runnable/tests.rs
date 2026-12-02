use super::*;
use crate::{
    net::{UdpOutcome, UdpPacketQueue, UdpTxBatch},
    rt::{DataExecutor, ExecutionConfig, MigrationHandle, mesh::WorkerMesh},
    testing::{run_local, test_host_ip},
};
use pulsebeam_queue::{Receiver, TrySendError, bounded};
use pulsebeam_udp::{SendReport, SendStop};
use std::{num::NonZeroUsize, thread::ThreadId};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

#[derive(Debug)]
enum Request {
    Ping(u8),
    Resume,
    Stop,
}

#[derive(Debug, PartialEq, Eq)]
enum Event {
    Pulse(u8, ThreadId),
    Submitted(u8),
    Ingress(u8),
    Feedback(u8),
    Deadline(Instant),
}

struct ProtectedOutput {
    staged: UdpTxBatch<u8>,
    input: Receiver<u8>,
    feedback: Receiver<u8>,
    deadline: Option<Instant>,
}

struct Probe {
    commands: Receiver<Request>,
    work: Option<ProtectedOutput>,
    events: mpsc::Sender<Event>,
}

impl Probe {
    fn emit(&self, event: Event) {
        self.events.try_send(event).unwrap();
    }
}

impl RunnableService for Probe {
    fn poll_runnable(&mut self, io: &mut RunnableIo, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if let Some(work) = &mut self.work
            && let Poll::Ready(()) = io.poll_deadline(cx, work.deadline)
            && let Some(deadline) = work.deadline.take()
        {
            self.emit(Event::Deadline(deadline));
        }
        // Readiness only borrows the stable owner inbox for this poll.
        {
            let ready = std::pin::pin!(self.commands.readable());
            if ready.poll(cx).is_pending() {
                return Poll::Pending;
            }
        }
        match self.commands.try_recv().unwrap() {
            Request::Ping(nonce) => self.emit(Event::Pulse(nonce, std::thread::current().id())),
            Request::Resume => {
                let work = self.work.as_mut().unwrap();
                let ingress = work.input.try_recv().unwrap();
                let feedback = work.feedback.try_recv().unwrap();
                let complete = work.staged.submit(
                    Instant::now(),
                    |_| true,
                    |offered| {
                        assert_eq!(offered.len(), 1, "accepted prefix was offered again");
                        SendReport {
                            accepted: 1,
                            stop: None,
                        }
                    },
                );
                assert_eq!(complete.completions.len(), 1);
                let completion = complete.completions.first().unwrap();
                assert_eq!(completion.outcome, UdpOutcome::Submitted);
                self.emit(Event::Ingress(ingress));
                self.emit(Event::Feedback(feedback));
                self.emit(Event::Submitted(completion.permit.unwrap()));
            }
            Request::Stop => return Poll::Ready(Ok(())),
        }
        io.yield_after_tick(cx);
        Poll::Pending
    }
}

async fn placement(migration: &MigrationHandle, id: usize, worker: usize, generation: u64) {
    while !migration.with_snapshot(|snapshot| {
        snapshot.is_some_and(|snapshot| {
            snapshot.workers.iter().any(|resident| {
                resident.worker == worker
                    && resident
                        .services
                        .iter()
                        .any(|entry| entry.id == id && entry.generation == generation)
            })
        })
    }) {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn exercise(config: ExecutionConfig) {
    let mut executor = DataExecutor::new(config, CancellationToken::new())
        .await
        .unwrap();
    let two = NonZeroUsize::new(2).unwrap();
    let (mesh, receivers) = WorkerMesh::new(two, NonZeroUsize::MIN);
    let [commands, neighbour] = <[_; 2]>::try_from(receivers).ok().unwrap();
    let to_owner = mesh.prepare(0).unwrap();
    let to_neighbour = mesh.prepare(1).unwrap();
    drop(mesh);
    let (input, accepted) = bounded(NonZeroUsize::MIN);
    let (feedback, pending_feedback) = bounded(NonZeroUsize::MIN);
    input.try_send(41).unwrap();
    feedback.try_send(42).unwrap();
    assert!(matches!(input.try_send(43), Err(TrySendError::Full(43))));

    let (events, mut observed) = mpsc::channel(8);
    let (neighbour_events, mut stationary) = mpsc::channel(2);
    let mut pending = UdpPacketQueue::with_capacity(2);
    let dst = ([127, 0, 0, 1], 6789).into();
    assert!(pending.push_with_handoff(dst, vec![1], Some(1)));
    assert!(pending.push_with_handoff(dst, vec![2], Some(2)));
    let mut staged = UdpTxBatch::preallocated();
    assert!(staged.append_from(&mut pending));
    assert!(staged.append_from(&mut pending));
    let first = staged.submit(
        Instant::now(),
        |_| true,
        |offered| {
            assert_eq!(offered.len(), 2);
            SendReport {
                accepted: 1,
                stop: Some(SendStop::Blocked),
            }
        },
    );
    assert_eq!(first.completions.len(), 1);
    assert_eq!(first.completions.first().unwrap().permit, Some(1));
    assert_eq!(
        first.completions.first().unwrap().outcome,
        UdpOutcome::Submitted
    );

    // Virtual time proves wake-up at the retained deadline. The native variant
    // leaves the same deadline outstanding to avoid a wall-clock timing race.
    let deadline = Instant::now() + Duration::from_secs(if cfg!(feature = "sim") { 2 } else { 60 });
    let registrar = executor.runnable_registrar();
    let neighbour = executor
        .spawn_runnable_on(
            1,
            0,
            Probe {
                commands: neighbour,
                work: None,
                events: neighbour_events,
            },
        )
        .await
        .unwrap();
    let mut owner = registrar
        .try_register_on(
            0,
            Probe {
                commands,
                work: Some(ProtectedOutput {
                    staged,
                    input: accepted,
                    feedback: pending_feedback,
                    deadline: Some(deadline),
                }),
                events,
            },
        )
        .unwrap();
    owner.wait_started().await.unwrap();
    let owner_id = owner.id();
    let owner = owner.into_join();
    let migration = executor.migration_handle().unwrap();
    let before = async {
        to_owner.try_send(Request::Ping(1)).unwrap();
        let Some(Event::Pulse(1, source)) = observed.recv().await else {
            panic!("owner did not start");
        };
        source
    }
    .await;
    let (moved, neighbour_thread) = tokio::join!(migration.move_service(owner_id, 1), async {
        for nonce in 0..8 {
            to_neighbour.send(Request::Ping(nonce)).await.unwrap();
            assert_eq!(stationary.recv().await, Some(Event::Pulse(nonce, before)));
        }
        before
    });
    moved.unwrap();
    placement(&migration, owner_id, 1, 1).await;
    placement(&migration, 1, 0, 0).await;
    to_owner.try_send(Request::Ping(2)).unwrap();
    let Some(Event::Pulse(2, destination)) = observed.recv().await else {
        panic!("original route did not reach the moved owner");
    };
    if !config.is_current_runtime() {
        assert_ne!(neighbour_thread, destination);
    }
    assert!(matches!(input.try_send(44), Err(TrySendError::Full(44))));
    to_owner.try_send(Request::Resume).unwrap();
    for expected in [Event::Ingress(41), Event::Feedback(42), Event::Submitted(2)] {
        assert_eq!(observed.recv().await, Some(expected));
    }
    if cfg!(feature = "sim") {
        assert_eq!(observed.recv().await, Some(Event::Deadline(deadline)));
    }
    to_owner.try_send(Request::Stop).unwrap();
    owner.join().await.unwrap();
    assert_eq!(
        migration
            .move_service(owner_id, 0)
            .await
            .unwrap_err()
            .kind(),
        io::ErrorKind::NotFound
    );
    assert!(matches!(input.try_send(45), Err(TrySendError::Closed(45))));
    assert!(matches!(
        to_owner.try_send(Request::Resume),
        Err(TrySendError::Closed(Request::Resume))
    ));
    assert_eq!(observed.recv().await, None);
    to_neighbour.try_send(Request::Ping(9)).unwrap();
    assert_eq!(stationary.recv().await, Some(Event::Pulse(9, before)));
    executor.finish().await.unwrap();
    assert_eq!(
        neighbour.join().await.unwrap_err().kind(),
        io::ErrorKind::Interrupted
    );
}

#[test]
fn late_runnables_use_configured_slots_and_reuse_capacity_after_join() {
    #[cfg(not(feature = "sim"))]
    let config = ExecutionConfig::default();
    #[cfg(feature = "sim")]
    let config = ExecutionConfig::on_current_runtime(1);
    run_local(test_host_ip("192.168.250.191"), async move {
        let mut executor = DataExecutor::new_with_extra_slots(config, CancellationToken::new(), 1)
            .await
            .unwrap();
        let probe = || {
            let (send, commands) = bounded(NonZeroUsize::MIN);
            (
                send,
                Probe {
                    commands,
                    work: None,
                    events: mpsc::channel(1).0,
                },
            )
        };
        let (bootstrap_route, bootstrap) = probe();
        let bootstrap_join = executor.spawn_runnable_on(0, 0, bootstrap).await.unwrap();
        let registrar = executor.runnable_registrar();
        assert_eq!(
            registrar
                .try_register_on_prepared::<Probe>(0, || Err(io::ErrorKind::NotFound.into()))
                .unwrap_err()
                .kind(),
            io::ErrorKind::NotFound
        );
        let (route, runnable) = probe();
        let mut first = registrar.try_register_on(0, runnable).unwrap();
        first.wait_started().await.unwrap();
        let first_id = first.id();
        assert_eq!(
            executor
                .spawn_runnable_on(first_id, 0, probe().1)
                .await
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
        assert_eq!(
            registrar.try_register_on(0, probe().1).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        let mut joins = RunnableJoins::default();
        joins.track(0, bootstrap_join);
        joins.track(first_id, first.into_join());
        assert!(joins.try_recv().is_none());
        assert!(
            futures_lite::future::poll_once(joins.readable())
                .await
                .is_none()
        );
        route.try_send(Request::Stop).unwrap();
        joins.readable().await;
        let (id, result) = joins.try_recv().unwrap();
        assert_eq!(id, first_id);
        assert!(matches!(result, RunnableRetirement::Joined(Ok(()))));
        assert!(joins.try_recv().is_none());

        let (_next_route, next) = probe();
        let second = registrar.try_register_on(0, next).unwrap();
        assert!(second.id() > first_id);
        bootstrap_route.send(Request::Stop).await.unwrap();
        joins.readable().await;
        let (id, result) = joins.try_recv().unwrap();
        assert_eq!(id, 0);
        assert!(matches!(result, RunnableRetirement::Joined(Ok(()))));
        assert!(
            futures_lite::future::poll_once(joins.readable())
                .await
                .is_none()
        );
        executor.finish().await.unwrap();
        assert_eq!(
            second.into_join().join().await.unwrap_err().kind(),
            io::ErrorKind::Interrupted
        );
        assert_eq!(
            registrar.try_register_on(0, probe().1).unwrap_err().kind(),
            io::ErrorKind::Interrupted
        );
    });
}

#[test]
fn dropped_retirement_receipt_does_not_confirm_an_exit() {
    let (failure, failed) = oneshot::channel();
    let (abandoned, lost) = oneshot::channel();
    let mut joins = RunnableJoins::default();
    joins.track(1, RunnableJoin(failed));
    joins.track(2, RunnableJoin(lost));

    drop(abandoned);
    assert!(matches!(
        joins.try_recv(),
        Some((2, RunnableRetirement::Lost))
    ));
    failure
        .send(Err(io::ErrorKind::Interrupted.into()))
        .unwrap();
    assert!(matches!(
        joins.try_recv(),
        Some((1, RunnableRetirement::Joined(Err(error)))) if error.kind() == io::ErrorKind::Interrupted
    ));
}

#[test]
fn live_runnable_keeps_its_prepared_routes_and_unfinished_work() {
    #[cfg(all(not(target_os = "linux"), not(feature = "sim")))]
    let config = ExecutionConfig::on_current_runtime(2);
    #[cfg(all(target_os = "linux", not(feature = "sim")))]
    let config = ExecutionConfig::new(crate::rt::Profile::Adaptive, 2, 1);
    #[cfg(feature = "sim")]
    let config = ExecutionConfig::on_current_runtime(2);
    run_local(test_host_ip("192.168.250.191"), async move {
        tokio::time::timeout(Duration::from_secs(10), exercise(config))
            .await
            .unwrap();
    });
}
