use crate::{entity::ConnectionId, participant::transport::UdpHandoff};
use pulsebeam_runtime::{net::UdpOutcome, rt::UdpDrainObserver};
use std::{cell::RefCell, task::Waker};

enum Probe {
    Armed(ConnectionId),
    Held {
        connection: ConnectionId,
        handoff: UdpHandoff,
        drain: UdpDrainObserver,
        waiter: Option<Waker>,
        released: bool,
    },
    Settled(ConnectionId, Settlement),
}

pub struct Settlement {
    pub transport: String,
    pub handoff_id: u64,
    pub outcome: UdpOutcome,
}

thread_local! {
    static PROBE: RefCell<Option<Probe>> = const { RefCell::new(None) };
}

pub fn arm(connection: ConnectionId) {
    assert!(super::super::residence::admitted_resident(connection).is_some());
    PROBE.with_borrow_mut(|probe| {
        assert!(probe.replace(Probe::Armed(connection)).is_none());
    });
}

pub(crate) fn poll_hold(
    connection: ConnectionId,
    handoff: UdpHandoff,
    observe_active: impl FnOnce() -> UdpDrainObserver,
    waker: &Waker,
) -> bool {
    PROBE.with_borrow_mut(|probe| match probe {
        Some(Probe::Armed(target)) if *target == connection => {
            let drain = observe_active();
            assert!(!drain.is_settled() && !drain.is_lost() && !drain.cutoff_requested());
            *probe = Some(Probe::Held {
                connection,
                handoff,
                drain,
                waiter: Some(waker.clone()),
                released: false,
            });
            true
        }
        Some(Probe::Held {
            connection: target,
            handoff: held,
            waiter,
            released,
            ..
        }) if *target == connection => {
            assert_eq!(*held, handoff);
            if !*released {
                *waiter = Some(waker.clone());
            }
            !*released
        }
        _ => false,
    })
}

/// `Some` names a live, unreleased turn. Its flag is the real writer cutoff request.
pub fn held(connection: ConnectionId) -> Option<bool> {
    PROBE.with_borrow(|probe| match probe {
        Some(Probe::Held {
            connection: target,
            drain,
            released: false,
            ..
        }) if *target == connection && !drain.is_settled() && !drain.is_lost() => {
            Some(drain.cutoff_requested())
        }
        _ => None,
    })
}

pub fn release_cutoff(connection: ConnectionId) {
    assert_eq!(held(connection), Some(true));
    let waker = PROBE.with_borrow_mut(|probe| {
        let Some(Probe::Held {
            released, waiter, ..
        }) = probe
        else {
            unreachable!("missing protected write");
        };
        *released = true;
        waiter.take()
    });
    if let Some(waker) = waker {
        waker.wake();
    }
}

pub(crate) fn record_settlement(
    connection: ConnectionId,
    handoff: UdpHandoff,
    outcome: UdpOutcome,
) {
    PROBE.with_borrow_mut(|probe| {
        if let Some(Probe::Held {
            connection: target,
            handoff: held,
            drain,
            released,
            ..
        }) = probe
            && *target == connection
        {
            assert_eq!(*held, handoff);
            assert!(*released && drain.is_settled());
            *probe = Some(Probe::Settled(
                connection,
                Settlement {
                    transport: handoff.permit.destination.to_string(),
                    handoff_id: handoff.permit.id,
                    outcome,
                },
            ));
        }
    });
}

pub fn take_settlement(connection: ConnectionId) -> Option<Settlement> {
    PROBE.with_borrow_mut(|probe| {
        if matches!(probe, Some(Probe::Settled(target, _)) if *target == connection)
            && let Some(Probe::Settled(_, settlement)) = probe.take()
        {
            Some(settlement)
        } else {
            None
        }
    })
}
