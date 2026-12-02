//! Final actor ownership from an actual SDK-internal rtc_event_log queue.
use super::*;
use std::sync::mpsc;

#[derive(Default)]
struct OutputObserved {
    bytes: CallbackState<Vec<u8>>,
    queue: CallbackState<Vec<u8>>,
    dropped_queue: CallbackState<Vec<u8>>,
    callback_returning: CallbackFlag,
    dropped: CallbackFlag,
    drop_after_callback: CallbackFlag,
}
struct DropFromOutput {
    owner: Shared<CallbackState<Option<ProductionSession>>>,
    observed: Shared<OutputObserved>,
    entered: mpsc::Sender<()>,
    release: mpsc::Receiver<()>,
}
impl EventLogOutputSink for DropFromOutput {
    fn is_active(&self) -> bool {
        true
    }
    fn write(&mut self, bytes: &[u8]) -> bool {
        self.observed
            .bytes
            .update(|log| log.extend_from_slice(bytes));
        let owner = self.owner.update(Option::take);
        if let Some(owner) = owner {
            let queue = TaskQueueContext::current()
                .expect("native log output did not run on its real SDK queue");
            let name = queue.name_bytes().to_vec();
            self.observed.queue.update(|queue| *queue = name);
            drop(owner);
            // Hold this actual output borrow open after final-owner handoff.
            // Teardown needs this same queue and must not reclaim its sink.
            self.entered.send(()).unwrap();
            self.release.recv_timeout(Duration::from_secs(10)).unwrap();
            self.observed.callback_returning.set(true, Ordering::SeqCst);
        }
        true
    }
}
impl Drop for DropFromOutput {
    fn drop(&mut self) {
        let name = TaskQueueContext::current()
            .map(|queue| queue.name_bytes().to_vec())
            .unwrap_or_default();
        self.observed.dropped_queue.update(|queue| *queue = name);
        self.observed.drop_after_callback.set(
            self.observed.callback_returning.get(Ordering::SeqCst),
            Ordering::SeqCst,
        );
        self.observed.dropped.set(true, Ordering::SeqCst);
    }
}

#[test]
fn actual_internal_log_queue_final_owner_drop_waits_for_output_callback_and_retires_on_role() {
    let _serial = serial_guard();
    let (trials, released, weak) = Trials::tracked();
    let mut actor = ProductionSession::builder(Default::default())
        .field_trials(trials)
        .event_logging(true)
        .build()
        .unwrap();
    let peer = actor.create_peer(Default::default()).unwrap();
    let owner = Shared::new(CallbackState::default());
    owner.update(|slot| *slot = Some(actor));
    let observed = Shared::<OutputObserved>::default();
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    owner.update(|slot| {
        // The pinned SDK StartLogging posts EncodeLogStart/WriteToOutput on
        // rtc_event_log and returns without waiting for that asynchronous write.
        slot.as_mut()
            .unwrap()
            .start_peer_event_log(
                peer,
                EventLogOutput::from_sink(DropFromOutput {
                    owner: owner.clone(),
                    observed: observed.clone(),
                    entered: entered_tx,
                    release: release_rx,
                }),
                Some(EventLogOutputPeriod::Immediate),
            )
            .unwrap();
    });
    entered_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("final actor Drop self-joined its SDK-internal log queue");
    assert!(owner.read(Option::is_none));
    observed
        .queue
        .read(|name| assert_eq!(name.as_slice(), b"rtc_event_log"));
    assert!(
        !observed.dropped.get(Ordering::SeqCst),
        "native teardown reclaimed a still-executing output borrow"
    );
    assert!(
        !observed.bytes.read(Vec::is_empty),
        "the real logger produced no encoded start event"
    );
    assert!(
        ControlledWorld::acquire(949, Duration::from_secs(3)).is_err(),
        "role/production lease released before internal callback returned"
    );
    release_tx.send(()).unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while !observed.dropped.get(Ordering::SeqCst) || !released.get(Ordering::SeqCst) {
        assert!(
            Instant::now() < deadline,
            "internal SDK queue retirement retained its sink/environment"
        );
        pause_for_native_callback();
    }
    assert!(observed.drop_after_callback.get(Ordering::SeqCst));
    observed.dropped_queue.read(|name| {
        assert_eq!(
            name.as_slice(),
            b"rtc_event_log",
            "selected output must be released by the same SDK queue after its active callback"
        );
    });
    assert!(weak.upgrade().is_none());
    loop {
        if let Ok(world) = ControlledWorld::acquire(950, Duration::from_secs(3)) {
            drop(world);
            break;
        }
        assert!(
            Instant::now() < deadline,
            "internal queue retirement did not release its SDK roles/production lease"
        );
        pause_for_native_callback();
    }
}
