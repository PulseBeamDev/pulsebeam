#![allow(clippy::expect_used, clippy::panic)]

use std::num::NonZeroUsize;

use pulsebeam_fabric::{
    Accepted, Closed, Delivery, Feedback as FeedbackEvent, LocalFabric, Published, Source,
    SubscribeError, Subscriber, Subscription, Transfer, TrySendError,
};
use pulsebeam_runtime::{
    collections::LocalBuffer,
    net::TxStaging,
    rt::{
        self,
        mesh::{MeshInbox, TryRecvError, WorkerMesh},
        readiness::{Readiness, Ready, Wake, Work},
    },
    time::{Duration, Instant},
};

#[derive(Debug, PartialEq, Eq)]
struct Payload(Box<[u8]>);

fn packet(value: u8) -> Payload {
    Payload(Box::new([value]))
}

#[derive(Debug, PartialEq, Eq)]
enum Feedback {
    Checkpoint(u16),
}

#[derive(Debug, PartialEq, Eq)]
struct Output {
    endpoint: u16,
    payload: Payload,
}

struct Consumer {
    subscriber: Subscriber,
    endpoint: u16,
}

impl Consumer {
    fn step(&mut self, fabric: &mut LocalFabric<Payload, Feedback>, tx: &mut TxStaging<Output>) {
        if tx.is_full() {
            return;
        }
        if let Some(Delivery { payload, .. }) = self
            .subscriber
            .try_recv(fabric)
            .expect("installed subscriber")
        {
            tx.try_stage(Output {
                endpoint: self.endpoint,
                payload,
            })
            .expect("checked capacity under exclusive ownership");
        }
    }
}

struct Classified {
    source: Source,
    payload: Payload,
}

fn classify(routes: &[(u8, Source)], key: u8, payload: Payload) -> Classified {
    let (_, source) = routes
        .iter()
        .find(|(tag, _)| *tag == key)
        .expect("fixture ingress match");
    Classified {
        source: *source,
        payload,
    }
}

fn subscribe(
    fabric: &mut LocalFabric<Payload, Feedback>,
    subscriber: Subscriber,
    source: Source,
    capacity: NonZeroUsize,
) -> Subscription {
    let interest = fabric
        .authorize_interest(source, subscriber, capacity, capacity)
        .expect("live allowed source");
    subscriber
        .subscribe(fabric, interest)
        .expect("binding installation")
}

#[test]
fn classified_input_through_exact_binding_to_bounded_logical_tx() {
    rt::block_on(async {
        let cap = NonZeroUsize::MIN;
        let mut fabric = LocalFabric::default();
        let source_a = fabric.provision_source();
        let source_b = fabric.provision_source();
        let reader_a = fabric.provision_subscriber();
        let reader_b = fabric.provision_subscriber();
        let sub_a = subscribe(&mut fabric, reader_a, source_a, cap);
        let sub_b = subscribe(&mut fabric, reader_b, source_b, cap);
        let routes = [(7, source_a), (8, source_b)];
        let mut a = Consumer {
            subscriber: reader_a,
            endpoint: 11,
        };
        let mut b = Consumer {
            subscriber: reader_b,
            endpoint: 12,
        };
        let mut tx_a = TxStaging::new(cap);
        let mut tx_b = TxStaging::new(cap);

        // Feedback is usable before any packet is published and does not
        // follow another subscriber even when both are on the same driver.
        sub_a
            .feedback(&mut fabric, Feedback::Checkpoint(41))
            .expect("installed feedback");
        let Err(TrySendError::Full(retry_update)) =
            sub_a.feedback(&mut fabric, Feedback::Checkpoint(42))
        else {
            panic!("feedback capacity must be bounded");
        };
        sub_b
            .feedback(&mut fabric, Feedback::Checkpoint(17))
            .expect("independent feedback");
        assert_eq!(
            source_b.try_feedback(&mut fabric),
            Ok(Some(FeedbackEvent {
                subscription: sub_b,
                update: Feedback::Checkpoint(17)
            }))
        );
        assert_eq!(
            source_a.try_feedback(&mut fabric),
            Ok(Some(FeedbackEvent {
                subscription: sub_a,
                update: Feedback::Checkpoint(41)
            }))
        );
        sub_a
            .feedback(&mut fabric, retry_update)
            .expect("slot released");

        let input = classify(&routes, 7, packet(1));
        let allocation = input.payload.0.as_ptr();
        input
            .source
            .publish(&mut fabric, input.payload)
            .expect("accepted");
        assert_eq!(tx_a.take_staged(), None);
        a.step(&mut fabric, &mut tx_a);

        let input = classify(&routes, 7, packet(2));
        input
            .source
            .publish(&mut fabric, input.payload)
            .expect("accepted");
        a.step(&mut fabric, &mut tx_a);
        let input = classify(&routes, 7, packet(3));
        let Err(TrySendError::Full(retry_packet)) =
            input.source.publish(&mut fabric, input.payload)
        else {
            panic!("full TX must not consume the next fabric delivery");
        };

        let input = classify(&routes, 8, packet(9));
        input
            .source
            .publish(&mut fabric, input.payload)
            .expect("independent path");
        b.step(&mut fabric, &mut tx_b);
        assert_eq!(
            tx_b.take_staged(),
            Some(Output {
                endpoint: 12,
                payload: packet(9)
            })
        );

        let first = tx_a.take_staged().expect("staged output");
        assert_eq!(first.payload.0.as_ptr(), allocation);
        assert_eq!(
            first,
            Output {
                endpoint: 11,
                payload: packet(1)
            }
        );
        a.step(&mut fabric, &mut tx_a);
        assert_eq!(
            tx_a.take_staged(),
            Some(Output {
                endpoint: 11,
                payload: packet(2)
            })
        );

        source_a
            .publish(&mut fabric, retry_packet)
            .expect("space after delivery");
        a.step(&mut fabric, &mut tx_a);
        assert_eq!(
            tx_a.take_staged(),
            Some(Output {
                endpoint: 11,
                payload: packet(3)
            })
        );
        assert_eq!(
            source_a.try_feedback(&mut fabric),
            Ok(Some(FeedbackEvent {
                subscription: sub_a,
                update: Feedback::Checkpoint(42)
            }))
        );
    })
    .expect("local runtime");
}

#[test]
fn an_unrelated_installation_cannot_resolve_the_handle() {
    let cap = NonZeroUsize::MIN;
    let mut original: LocalFabric<Payload, Feedback> = LocalFabric::default();
    let stale = original.provision_source();
    let stale_reader = original.provision_subscriber();
    let stale_sub = subscribe(&mut original, stale_reader, stale, cap);
    drop(original);

    let mut replacement = LocalFabric::default();
    let subscriber = replacement.provision_subscriber();
    let Err(TrySendError::Closed(unaccepted)) = stale.publish(&mut replacement, packet(11)) else {
        panic!("retired lifetime must not be resolved");
    };
    assert_eq!(unaccepted, packet(11));
    assert_eq!(stale_reader.try_recv(&mut replacement), Err(Closed));
    assert_eq!(subscriber.try_recv(&mut replacement), Ok(None));
    assert!(matches!(
        stale_sub.feedback(&mut replacement, Feedback::Checkpoint(9)),
        Err(TrySendError::Closed(Feedback::Checkpoint(9)))
    ));
}

#[test]
fn one_reader_rotates_ready_interests_and_fences_retired_feedback() {
    let cap = NonZeroUsize::new(2).expect("nonzero capacity");
    let mut fabric = LocalFabric::default();
    let reader = fabric.provision_subscriber();
    for _ in 0..64 {
        let idle = fabric.provision_source();
        subscribe(&mut fabric, reader, idle, cap);
    }
    let source_a = fabric.provision_source();
    let source_b = fabric.provision_source();
    let sub_a = subscribe(&mut fabric, reader, source_a, cap);
    let sub_b = subscribe(&mut fabric, reader, source_b, cap);
    assert_eq!(reader.is_readable(&fabric), Ok(false));

    source_a.publish(&mut fabric, packet(1)).expect("first");
    assert_eq!(reader.is_readable(&fabric), Ok(true));
    assert_eq!(reader.is_readable(&fabric), Ok(true));
    source_a
        .publish(&mut fabric, packet(2))
        .expect("consecutive");
    source_b
        .publish(&mut fabric, packet(3))
        .expect("independent");
    for (subscription, byte) in [(sub_a, 1), (sub_b, 3), (sub_a, 2)] {
        assert_eq!(
            reader.try_recv(&mut fabric),
            Ok(Some(Delivery {
                subscription,
                payload: packet(byte)
            }))
        );
    }

    source_a
        .publish(&mut fabric, packet(4))
        .expect("pending at close");
    sub_a
        .feedback(&mut fabric, Feedback::Checkpoint(5))
        .expect("pending feedback");
    let mut retired = sub_a.close(&mut fabric).expect("live interest");
    assert_eq!(retired.delivery.pop(), Some(packet(4)));
    assert_eq!(
        retired.feedback.as_mut().and_then(LocalBuffer::pop),
        Some(Feedback::Checkpoint(5))
    );
    let replacement_source = fabric.provision_source();
    let replacement = subscribe(&mut fabric, reader, replacement_source, cap);
    assert_ne!(replacement, sub_a);
    assert!(matches!(
        sub_a.feedback(&mut fabric, Feedback::Checkpoint(6)),
        Err(TrySendError::Closed(Feedback::Checkpoint(6)))
    ));
    assert_eq!(source_a.try_feedback(&mut fabric), Ok(None));
    assert_eq!(replacement_source.try_feedback(&mut fabric), Ok(None));
    assert_eq!(reader.is_readable(&fabric), Ok(false));
    assert_eq!(reader.try_recv(&mut fabric), Ok(None));

    replacement_source
        .publish(&mut fabric, packet(7))
        .expect("on new binding");
    assert_eq!(
        reader.try_recv(&mut fabric),
        Ok(Some(Delivery {
            subscription: replacement,
            payload: packet(7)
        }))
    );
}

#[test]
fn prepared_group_dispatch_visits_only_installed_destinations() {
    for unrelated in [0, 16_384] {
        let cap = NonZeroUsize::MIN;
        let mut fabric = LocalFabric::default();
        for _ in 0..unrelated {
            let idle = fabric.provision_source();
            let reader = fabric.provision_subscriber();
            subscribe(&mut fabric, reader, idle, cap);
        }
        let cap_two = NonZeroUsize::new(2).expect("nonzero capacity");
        let source = fabric
            .provision_best_effort_source(cap_two, |value: &Payload| Payload(value.0.clone()));
        let slow = fabric.provision_subscriber();
        let fast = fabric.provision_subscriber();
        let unrelated_reader = fabric.provision_subscriber();
        let grant = fabric
            .authorize_interest(source, fast, cap, cap)
            .expect("authorized fast reader");
        assert_eq!(
            unrelated_reader.subscribe(&mut fabric, grant),
            Err(SubscribeError::WrongSubscriber)
        );
        let slow_binding = subscribe(&mut fabric, slow, source, cap);
        let fast_binding = subscribe(&mut fabric, fast, source, cap);
        let grant = fabric
            .authorize_interest(source, unrelated_reader, cap, cap)
            .expect("source exists");
        assert_eq!(
            unrelated_reader.subscribe(&mut fabric, grant),
            Err(SubscribeError::DestinationLimit)
        );

        let outcome = source
            .publish(&mut fabric, packet(1))
            .expect("both paths writable");
        assert_eq!(
            outcome,
            Published {
                admitted: 2,
                ..Published::default()
            }
        );
        assert_eq!(
            fast.try_recv(&mut fabric),
            Ok(Some(Delivery {
                subscription: fast_binding,
                payload: packet(1)
            }))
        );
        let outcome = source
            .publish(&mut fabric, packet(2))
            .expect("slow path does not block the fast path");
        assert_eq!(
            outcome,
            Published {
                admitted: 1,
                saturated: 1,
                ..Published::default()
            }
        );
        let Err(TrySendError::Full(unaccepted)) = source.publish(&mut fabric, packet(3)) else {
            panic!("all destinations full");
        };
        assert_eq!(unaccepted, packet(3));

        assert_eq!(
            fast.try_recv(&mut fabric),
            Ok(Some(Delivery {
                subscription: fast_binding,
                payload: packet(2)
            }))
        );
        assert_eq!(
            slow.try_recv(&mut fabric),
            Ok(Some(Delivery {
                subscription: slow_binding,
                payload: packet(1)
            }))
        );
        assert_eq!(slow.try_recv(&mut fabric), Ok(None));
        fast_binding
            .feedback(&mut fabric, Feedback::Checkpoint(7))
            .expect("exact fast path");
        slow_binding
            .feedback(&mut fabric, Feedback::Checkpoint(9))
            .expect("exact slow path");
        assert_eq!(
            source.try_feedback(&mut fabric),
            Ok(Some(FeedbackEvent {
                subscription: fast_binding,
                update: Feedback::Checkpoint(7)
            }))
        );
        assert_eq!(
            source.try_feedback(&mut fabric),
            Ok(Some(FeedbackEvent {
                subscription: slow_binding,
                update: Feedback::Checkpoint(9)
            }))
        );

        drop(slow_binding.close(&mut fabric).expect("retire slow path"));
        let outcome = source
            .publish(&mut fabric, unaccepted)
            .expect("only fast path installed now");
        assert_eq!(
            outcome,
            Published {
                admitted: 1,
                ..Published::default()
            }
        );
        assert_eq!(
            fast.try_recv(&mut fabric),
            Ok(Some(Delivery {
                subscription: fast_binding,
                payload: packet(3)
            }))
        );
    }
}

#[test]
fn driver_visits_only_actionable_owners_and_keeps_deferred_input() {
    rt::block_on(async {
        for installed in [64, 16_384] {
            let cap = NonZeroUsize::MIN;
            let mut fabric = LocalFabric::default();
            let mut driver = Readiness::default();
            let now = Instant::now();
            let due = now + Duration::from_millis(1);
            // The first four have queued deliveries. All the others have real,
            // installed readers and bindings but no actionable work.
            let mut active = (0..installed)
                .filter_map(|id| {
                    let subscriber = fabric.provision_subscriber();
                    let source = fabric.provision_source();
                    let subscription = subscribe(&mut fabric, subscriber, source, cap);
                    assert!(driver.register(id));
                    if id >= 4 {
                        return None;
                    }
                    source.publish(&mut fabric, packet(7)).expect("queued");
                    assert_eq!(subscriber.is_readable(&fabric), Ok(true));
                    assert!(driver.update(
                        id,
                        Work {
                            read: id == 2,
                            deadline: (id == 1).then_some(due),
                            ..Work::default()
                        }
                    ));
                    let consumer = Consumer {
                        subscriber,
                        endpoint: id,
                    };
                    let mut tx = TxStaging::new(cap);
                    if id == 0 {
                        tx.try_stage(Output {
                            endpoint: id,
                            payload: packet(6),
                        })
                        .expect("fill TX");
                    }
                    Some((consumer, tx, subscription))
                })
                .collect::<Vec<_>>();

            let mut visits = Vec::new();
            // Stop after one bounded step. Full, paced, and disabled all
            // remain queued, but none is an eligible read yet.
            let (id, work) = driver.take(now).expect("only enabled unpaced reader");
            visits.push(id);
            assert_eq!(
                (id, work),
                (
                    2,
                    Ready {
                        read: true,
                        ..Ready::default()
                    }
                )
            );
            let (consumer, tx, _) = active.get_mut(usize::from(id)).expect("owner");
            consumer.step(&mut fabric, tx);
            assert_eq!(
                tx.take_staged(),
                Some(Output {
                    endpoint: id,
                    payload: packet(7)
                })
            );
            assert_eq!(driver.take(now), None);

            // TX capacity, pacing, and administrative read enablement open
            // separately. No operation closes or recreates a subscription.
            assert!(driver.update(
                0,
                Work {
                    write: true,
                    ..Work::default()
                }
            ));
            let (id, work) = driver.take(now).expect("TX became writable");
            visits.push(id);
            assert_eq!(
                (id, work),
                (
                    0,
                    Ready {
                        write: true,
                        ..Ready::default()
                    }
                )
            );
            let (consumer, tx, _) = active.get_mut(usize::from(id)).expect("owner");
            assert!(tx.is_full());
            assert_eq!(
                tx.take_staged(),
                Some(Output {
                    endpoint: id,
                    payload: packet(6)
                })
            );
            assert!(
                driver.update(
                    id,
                    Work {
                        read: !tx.is_full()
                            && consumer
                                .subscriber
                                .is_readable(&fabric)
                                .expect("subscriber"),
                        ..Work::default()
                    }
                )
            );
            assert!(driver.update(
                3,
                Work {
                    read: true,
                    ..Work::default()
                }
            ));
            for expected in [0, 3] {
                let (id, work) = driver.take(now).expect("eligible reader");
                visits.push(id);
                assert_eq!(
                    (id, work),
                    (
                        expected,
                        Ready {
                            read: true,
                            ..Ready::default()
                        }
                    )
                );
                let (consumer, tx, _) = active.get_mut(usize::from(id)).expect("owner");
                consumer.step(&mut fabric, tx);
                assert_eq!(
                    tx.take_staged(),
                    Some(Output {
                        endpoint: id,
                        payload: packet(7)
                    })
                );
            }
            assert_eq!(driver.take(now), None);

            let (id, work) = driver.take(due).expect("pace expired");
            visits.push(id);
            assert_eq!(
                (id, work),
                (
                    1,
                    Ready {
                        timeout: true,
                        ..Ready::default()
                    }
                )
            );
            let (consumer, tx, binding) = active.get_mut(usize::from(id)).expect("owner");
            assert!(
                driver.update(
                    id,
                    Work {
                        read: consumer
                            .subscriber
                            .is_readable(&fabric)
                            .expect("subscriber"),
                        ..Work::default()
                    }
                )
            );
            let (id, work) = driver.take(due).expect("paced reader now eligible");
            visits.push(id);
            assert!(work.read);
            assert_eq!(
                consumer.subscriber.try_recv(&mut fabric),
                Ok(Some(Delivery {
                    subscription: *binding,
                    payload: packet(7)
                }))
            );
            assert!(!tx.is_full());
            assert_eq!(driver.take(due), None);
            assert_eq!(visits, [2, 0, 0, 3, 1, 1]);
        }
    })
    .expect("local runtime");
}

#[test]
fn mixed_dispatch_transfers_once_per_worker_and_keeps_the_consumer() {
    async fn frame(
        lane: &mut MeshInbox<Transfer<Payload, Feedback>>,
    ) -> Transfer<Payload, Feedback> {
        let mut readiness = Readiness::<()>::default();
        assert_eq!(readiness.wait(Some(lane)).await, Wake::Readable);
        let publication = lane.try_recv().expect("readiness did not dequeue");
        assert!(matches!(lane.try_recv(), Err(TryRecvError::Empty)));
        publication
    }

    async fn dispatch_frame(
        owner: &mut LocalFabric<Payload, Feedback>,
        lane: &mut MeshInbox<Transfer<Payload, Feedback>>,
    ) -> usize {
        let Accepted::Publication(result) = owner
            .accept_transfer(frame(lane).await)
            .expect("publication accepted")
        else {
            panic!("expected publication");
        };
        result.admitted
    }

    fn expect_tx(
        owner: &mut LocalFabric<Payload, Feedback>,
        reader: Subscriber,
        endpoint: u16,
        value: u8,
    ) {
        let mut consumer = Consumer {
            subscriber: reader,
            endpoint,
        };
        let mut tx = TxStaging::new(NonZeroUsize::MIN);
        consumer.step(owner, &mut tx);
        assert_eq!(
            tx.take_staged(),
            Some(Output {
                endpoint,
                payload: packet(value)
            })
        );
        assert_eq!(reader.is_readable(owner), Ok(false));
    }

    rt::block_on(async {
        let cap = NonZeroUsize::MIN;
        let workers = NonZeroUsize::new(3).expect("origin and two peer workers");
        let (mesh, inboxes) = WorkerMesh::new(workers, cap);
        let Ok([mut lane_a, mut lane_b, mut lane_origin]) = <[_; 3]>::try_from(inboxes) else {
            panic!("two inbound owners");
        };
        let reverse = mesh.prepare(2).expect("origin lane");
        let mut origin = LocalFabric::default();
        let mut a = LocalFabric::default();
        let mut b = LocalFabric::default();
        let source = origin.provision_best_effort_source(
            NonZeroUsize::new(3).expect("three targets"),
            |p: &Payload| Payload(p.0.clone()),
        );
        let local = origin.provision_subscriber();
        subscribe(&mut origin, local, source, cap);
        origin
            .provision_replica(source, &mut a)
            .expect("replica on first worker");
        origin
            .provision_replica(source, &mut b)
            .expect("replica on second worker");
        let a1 = a.provision_subscriber();
        let a2 = a.provision_subscriber();
        let b1 = b.provision_subscriber();
        subscribe(&mut a, a1, source, cap);
        let replaced = subscribe(&mut a, a2, source, cap);
        subscribe(&mut b, b1, source, cap);
        origin
            .prepare_peer(
                source,
                &mut a,
                mesh.prepare(0).expect("first lane"),
                reverse.clone(),
            )
            .expect("prepare group A");
        origin
            .prepare_peer(
                source,
                &mut b,
                mesh.prepare(1).expect("second lane"),
                reverse.clone(),
            )
            .expect("prepare group B");
        assert!(matches!(
            source.publish(&mut a, packet(0)),
            Err(TrySendError::Closed(_))
        ));

        // Feedback uses the same mesh, even before the first publication.
        replaced
            .feedback(&mut a, Feedback::Checkpoint(7))
            .expect("reverse lane admission");
        assert_eq!(source.try_feedback(&mut origin), Ok(None));
        let Err(TrySendError::Full(retry)) = replaced.feedback(&mut a, Feedback::Checkpoint(8))
        else {
            panic!("the full lane returns the original update");
        };
        assert_eq!(retry, Feedback::Checkpoint(8));
        assert_eq!(
            origin
                .accept_transfer(frame(&mut lane_origin).await)
                .expect("origin admission"),
            Accepted::Feedback
        );
        replaced
            .feedback(&mut a, retry)
            .expect("reverse lane writable");
        let Err(TrySendError::Full(deferred)) =
            origin.accept_transfer(frame(&mut lane_origin).await)
        else {
            panic!("the full exact binding returns the in-transit update");
        };
        assert_eq!(
            source.try_feedback(&mut origin),
            Ok(Some(FeedbackEvent {
                subscription: replaced,
                update: Feedback::Checkpoint(7),
            }))
        );
        assert_eq!(
            origin
                .accept_transfer(deferred)
                .expect("retry after capacity returned"),
            Accepted::Feedback
        );

        assert_eq!(
            source
                .publish(&mut origin, packet(1))
                .expect("three targets"),
            Published {
                admitted: 3,
                ..Published::default()
            }
        );
        expect_tx(&mut origin, local, 10, 1);
        assert_eq!(a1.is_readable(&a), Ok(false));
        assert_eq!(dispatch_frame(&mut b, &mut lane_b).await, 1);
        expect_tx(&mut b, b1, 21, 1);

        // While the first worker is saturated, local delivery and the other
        // worker progress. One transfer then fans out to both first-worker readers.
        assert_eq!(
            source
                .publish(&mut origin, packet(2))
                .expect("independent peers"),
            Published {
                admitted: 2,
                saturated: 1,
                ..Published::default()
            }
        );
        expect_tx(&mut origin, local, 10, 2);
        assert_eq!(dispatch_frame(&mut a, &mut lane_a).await, 2);
        expect_tx(&mut a, a1, 11, 1);
        expect_tx(&mut a, a2, 12, 1);
        assert_eq!(dispatch_frame(&mut b, &mut lane_b).await, 1);
        expect_tx(&mut b, b1, 21, 2);

        source
            .publish(&mut origin, packet(3))
            .expect("old prepared group");
        let stale = frame(&mut lane_a).await;
        replaced
            .feedback(&mut a, Feedback::Checkpoint(9))
            .expect("in flight while the group changes");
        let stale_feedback = frame(&mut lane_origin).await;
        drop(
            replaced
                .close(&mut a)
                .expect("retire one exact subscription"),
        );
        let replacement = a.provision_subscriber();
        let replacement_binding = subscribe(&mut a, replacement, source, cap);
        let retired = origin
            .prepare_peer(
                source,
                &mut a,
                mesh.prepare(0).expect("first lane"),
                reverse.clone(),
            )
            .expect("replace group");
        let Ok([mut retired]) = <[_; 1]>::try_from(retired) else {
            panic!("one exact feedback owner retired");
        };
        assert_eq!(retired.subscription, replaced);
        assert_eq!(retired.updates.pop(), Some(Feedback::Checkpoint(8)));
        assert!(matches!(
            origin.accept_transfer(stale_feedback),
            Err(TrySendError::Closed(_))
        ));
        assert_eq!(source.try_feedback(&mut origin), Ok(None));
        replacement_binding
            .feedback(&mut a, Feedback::Checkpoint(10))
            .expect("replacement");
        assert_eq!(
            origin
                .accept_transfer(frame(&mut lane_origin).await)
                .expect("origin admission"),
            Accepted::Feedback
        );
        assert_eq!(
            source.try_feedback(&mut origin),
            Ok(Some(FeedbackEvent {
                subscription: replacement_binding,
                update: Feedback::Checkpoint(10),
            }))
        );
        assert!(matches!(
            a.accept_transfer(stale),
            Err(TrySendError::Closed(_))
        ));
        assert_eq!(replacement.is_readable(&a), Ok(false));
        expect_tx(&mut origin, local, 10, 3);
        assert_eq!(dispatch_frame(&mut b, &mut lane_b).await, 1);
        expect_tx(&mut b, b1, 21, 3);

        source
            .publish(&mut origin, packet(4))
            .expect("new prepared group");
        assert_eq!(dispatch_frame(&mut a, &mut lane_a).await, 2);
        expect_tx(&mut a, a1, 11, 4);
        expect_tx(&mut a, replacement, 13, 4);
    })
    .expect("local runtime");
}
