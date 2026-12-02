#![allow(clippy::expect_used, clippy::panic)]

use std::num::NonZeroUsize;

use pulsebeam_fabric::{Closed, LocalFabric, Source, Subscription, TrySendError};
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
    subscriber: Subscription,
    endpoint: u16,
}

impl Consumer {
    fn step(&mut self, fabric: &mut LocalFabric<Payload, Feedback>, tx: &mut TxStaging<Output>) {
        if tx.is_full() {
            return;
        }
        if let Some(payload) = self.subscriber.try_recv(fabric).expect("installed binding") {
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

#[test]
fn classified_input_through_exact_binding_to_bounded_logical_tx() {
    rt::block_on(async {
        let cap = NonZeroUsize::MIN;
        let mut fabric = LocalFabric::default();
        let (source_a, sub_a) = fabric.install(cap, cap);
        let (source_b, sub_b) = fabric.install(cap, cap);
        let routes = [(7, source_a), (8, source_b)];
        let mut a = Consumer {
            subscriber: sub_a,
            endpoint: 11,
        };
        let mut b = Consumer {
            subscriber: sub_b,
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
            Ok(Some(Feedback::Checkpoint(17)))
        );
        assert_eq!(
            source_a.try_feedback(&mut fabric),
            Ok(Some(Feedback::Checkpoint(41)))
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
            Ok(Some(Feedback::Checkpoint(42)))
        );
    })
    .expect("local runtime");
}

#[test]
fn an_unrelated_installation_cannot_resolve_the_handle() {
    let cap = NonZeroUsize::MIN;
    let mut original: LocalFabric<Payload, Feedback> = LocalFabric::default();
    let (stale, stale_sub) = original.install(cap, cap);
    drop(original);

    let mut replacement = LocalFabric::default();
    let (_, subscriber) = replacement.install(cap, cap);
    let Err(TrySendError::Closed(unaccepted)) = stale.publish(&mut replacement, packet(11)) else {
        panic!("retired lifetime must not be resolved");
    };
    assert_eq!(unaccepted, packet(11));
    assert_eq!(stale_sub.try_recv(&mut replacement), Err(Closed));
    assert_eq!(subscriber.try_recv(&mut replacement), Ok(None));
    assert!(matches!(
        stale_sub.feedback(&mut replacement, Feedback::Checkpoint(9)),
        Err(TrySendError::Closed(Feedback::Checkpoint(9)))
    ));
}
