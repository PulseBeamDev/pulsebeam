#![allow(clippy::expect_used, clippy::panic)]

use std::num::NonZeroUsize;

use pulsebeam_fabric::{
    Closed, Delivery, Feedback as FeedbackEvent, LocalFabric, Published, Source, SubscribeError,
    Subscriber, Subscription, TrySendError,
};
use pulsebeam_runtime::{net::TxStaging, rt};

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

    source_a.publish(&mut fabric, packet(1)).expect("first");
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
    assert_eq!(retired.feedback.pop(), Some(Feedback::Checkpoint(5)));
    let replacement_source = fabric.provision_source();
    let replacement = subscribe(&mut fabric, reader, replacement_source, cap);
    assert_ne!(replacement, sub_a);
    assert!(matches!(
        sub_a.feedback(&mut fabric, Feedback::Checkpoint(6)),
        Err(TrySendError::Closed(Feedback::Checkpoint(6)))
    ));
    assert_eq!(source_a.try_feedback(&mut fabric), Ok(None));
    assert_eq!(replacement_source.try_feedback(&mut fabric), Ok(None));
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
                saturated: 0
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
                saturated: 1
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
                saturated: 0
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
