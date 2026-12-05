use crate::{entity::ConnectionId, participant::transport::UdpHandoff};
use pulsebeam_runtime::net::UdpBinding;
use std::{cell::RefCell, collections::HashMap, task::Waker};

#[derive(Default)]
struct Evidence {
    residents: HashMap<ConnectionId, usize>,
    receipt: Option<Receipt>,
}

enum Receipt {
    Armed(ConnectionId),
    Held {
        connection: ConnectionId,
        handoff: UdpHandoff,
        binding: UdpBinding,
        worker: usize,
        waiter: Option<Waker>,
        released: bool,
    },
    Settled {
        connection: ConnectionId,
        from: usize,
        at: usize,
    },
}

thread_local! {
    static EVIDENCE: RefCell<Evidence> = RefCell::new(Evidence::default());
}

pub(crate) fn record_started_rtc(connection: ConnectionId, resident: usize) {
    EVIDENCE.with_borrow_mut(|e| assert!(e.residents.insert(connection, resident).is_none()));
}

pub(crate) fn record_joined_rtc(connection: ConnectionId) {
    EVIDENCE.with_borrow_mut(|e| {
        e.residents.remove(&connection);
    });
}

pub fn rtc_resident(connection: ConnectionId) -> Option<usize> {
    EVIDENCE.with_borrow(|e| e.residents.get(&connection).copied())
}

pub fn arm_rtc_udp_receipt(connection: ConnectionId) {
    EVIDENCE.with_borrow_mut(|e| {
        assert!(e.residents.contains_key(&connection));
        assert!(e.receipt.replace(Receipt::Armed(connection)).is_none());
    });
}

pub(crate) fn hold_rtc_udp_receipt(
    connection: ConnectionId,
    handoff: UdpHandoff,
    binding: UdpBinding,
) -> bool {
    EVIDENCE.with_borrow_mut(|e| {
        if !matches!(e.receipt, Some(Receipt::Armed(target)) if target == connection) {
            return false;
        }
        let Some(worker) = pulsebeam_runtime::rt::current_worker() else {
            return false;
        };
        e.receipt = Some(Receipt::Held {
            connection,
            handoff,
            binding,
            worker,
            waiter: None,
            released: false,
        });
        true
    })
}

pub fn rtc_udp_receipt_held(connection: ConnectionId) -> bool {
    EVIDENCE.with_borrow(|e| matches!(&e.receipt, Some(Receipt::Held { connection: target, released: false, .. }) if *target == connection))
}

pub fn release_rtc_udp_receipt(connection: ConnectionId) {
    let wake = EVIDENCE.with_borrow_mut(|e| {
        let Some(Receipt::Held {
            connection: target,
            released,
            waiter,
            ..
        }) = &mut e.receipt
        else {
            panic!("protected receipt has not arrived");
        };
        assert_eq!(*target, connection);
        assert!(!*released);
        *released = true;
        waiter.take()
    });
    if let Some(waker) = wake {
        waker.wake();
    }
}

pub(crate) fn rtc_udp_release_ready(connection: ConnectionId, waker: &Waker) -> bool {
    EVIDENCE.with_borrow_mut(|e| {
        let Some(Receipt::Held {
            connection: target,
            released,
            waiter,
            ..
        }) = &mut e.receipt
        else {
            panic!("protected receipt probe was lost");
        };
        assert_eq!(*target, connection);
        if !*released {
            *waiter = Some(waker.clone());
        }
        *released
    })
}

pub(crate) fn record_rtc_udp_settled(
    connection: ConnectionId,
    handoff: UdpHandoff,
    binding: UdpBinding,
) {
    EVIDENCE.with_borrow_mut(|e| {
        let Some(Receipt::Held {
            connection: target,
            handoff: held,
            binding: socket,
            worker: from,
            released: true,
            ..
        }) = e.receipt.take()
        else {
            panic!("settled a different protected receipt");
        };
        assert_eq!((target, held, socket), (connection, handoff, binding));
        let Some(at) = pulsebeam_runtime::rt::current_worker() else {
            panic!("RTC receipt settled outside a data worker");
        };
        e.receipt = Some(Receipt::Settled {
            connection,
            from,
            at,
        });
    });
}

pub fn take_rtc_udp_settlement(connection: ConnectionId) -> Option<(usize, usize)> {
    EVIDENCE.with_borrow_mut(|e| {
        let Some(Receipt::Settled {
            connection: target,
            from,
            at,
        }) = e.receipt.as_ref()
        else {
            return None;
        };
        assert_eq!(*target, connection);
        let workers = (*from, *at);
        e.receipt = None;
        Some(workers)
    })
}
