use std::{
    future::Future,
    num::NonZeroU64,
    pin::Pin,
    task::{Context, Poll},
};

use pulsebeam_runtime::{
    sync::oneshot,
    time::{Duration, Instant},
};

use crate::fabric::target_demand::{LEASE_MS, Projection};

const SAMPLE_INTERVAL: Duration = Duration::from_millis(150);
const SAMPLE_LIFETIME: Duration = Duration::from_millis(350);
const RENEW_AFTER: Duration = Duration::from_millis(LEASE_MS as u64 / 2);

type Receipt = oneshot::Receiver<Option<Projection>>;

#[derive(Default)]
pub(super) struct ProjectionTx {
    next: Option<Instant>,
    generation: u64,
    last_sent: Option<(Option<Projection>, Instant)>,
    // A share may arrive one refresh behind. Never extend its originating lease.
    budget_until: [Option<Instant>; 2],
    sample: Option<Sample>,
}

struct Sample {
    expires: Instant,
    receipt: Option<Receipt>,
    projection: Option<Projection>,
    attempted: bool,
}

impl ProjectionTx {
    pub(super) fn poll_delivery(&mut self, cx: &mut Context<'_>) -> bool {
        let Some(sample) = self.sample.as_mut().filter(|sample| !sample.attempted) else {
            return false;
        };
        if let Some(receipt) = &mut sample.receipt
            && let Poll::Ready(result) = Pin::new(receipt).poll(cx)
        {
            sample.projection = result.unwrap_or(Some(Projection::Whole));
            sample.receipt = None;
        }
        self.delivery_ready()
    }

    pub(super) fn delivery_ready(&self) -> bool {
        self.sample
            .as_ref()
            .is_some_and(|sample| !sample.attempted && sample.receipt.is_none())
    }

    pub(super) fn take_budget(&mut self, generation: NonZeroU64, now: Instant) -> Option<Instant> {
        let age = usize::try_from(self.generation.checked_sub(generation.get())?).ok()?;
        let until = self.budget_until.get(age).copied().flatten()?;
        self.budget_until.get_mut(age..)?.fill(None);
        (now < until).then_some(until)
    }

    pub(super) fn step(
        &mut self,
        now: Instant,
        sample: impl FnOnce() -> Receipt,
        mut send: impl FnMut(NonZeroU64, Option<Projection>) -> bool,
    ) {
        if let Some(expired) = self.sample.as_mut().filter(|sample| now >= sample.expires) {
            expired.attempted = true;
            if !self.send_update(now, Some(Projection::Whole), &mut send) {
                return;
            }
            self.sample = None;
        }
        if let Some(pending) = &mut self.sample {
            if let Some(receipt) = &mut pending.receipt {
                pending.projection = match receipt.try_recv() {
                    Ok(result) => result,
                    Err(oneshot::error::TryRecvError::Empty) => return,
                    Err(oneshot::error::TryRecvError::Closed) => Some(Projection::Whole),
                };
                pending.receipt = None;
            }
            let projection = pending.projection;
            // Backpressure retries on the regular ownership turn.
            pending.attempted = true;
            if self.send_update(now, projection, &mut send) {
                self.sample = None;
            }
            return;
        }
        if self.next.is_none_or(|next| now >= next) {
            self.next = now.checked_add(SAMPLE_INTERVAL);
            let Some(expires) = now.checked_add(SAMPLE_LIFETIME) else {
                return;
            };
            self.sample = Some(Sample {
                expires,
                receipt: Some(sample()),
                projection: None,
                attempted: false,
            });
        }
    }

    fn send_update(
        &mut self,
        now: Instant,
        projection: Option<Projection>,
        send: impl FnOnce(NonZeroU64, Option<Projection>) -> bool,
    ) -> bool {
        // Each binding owns its own aggregate. Only a live lease needs renewal.
        if let Some((previous, sent)) = self.last_sent
            && projection == previous
            && (projection.is_none() || now.saturating_duration_since(sent) < RENEW_AFTER)
        {
            return true;
        }
        let Some(generation) = self.generation.checked_add(1).and_then(NonZeroU64::new) else {
            return false;
        };
        if !send(generation, projection) {
            return false;
        }
        self.last_sent = Some((projection, now));
        self.generation = generation.get();
        self.budget_until = if matches!(projection, Some(Projection::Targets { .. })) {
            [
                now.checked_add(Duration::from_millis(u64::from(LEASE_MS))),
                self.budget_until[0],
            ]
        } else {
            [None; 2]
        };
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn samples_refresh_and_withdraw_without_accepting_stale_budget() {
        use pulsebeam_core::dd::evidence::{ProjectionContext, TargetSet};

        let mut tx = ProjectionTx::default();
        let origin = Instant::now();
        let context = ProjectionContext {
            attachment: 100,
            active_targets: 0b11,
        };
        let demand = |mask| Projection::targets(context, TargetSet::new(mask).unwrap());
        let [base, union] = [demand(0b01), demand(0b11)];
        let sample = |tx: &mut ProjectionTx, n: u32, expected| {
            let now = origin + SAMPLE_INTERVAL * (n - 1);
            let (reply, receipt) = oneshot::channel();
            reply.send(expected).unwrap();
            tx.step(now, || receipt, |_, _| unreachable!());
            let mut sent = None;
            tx.step(
                now,
                || unreachable!(),
                |generation, projection| {
                    assert!(sent.replace((generation.get(), projection)).is_none());
                    true
                },
            );
            assert_eq!(sent, Some((u64::from(n), expected)));
        };
        let budget = |n| NonZeroU64::new(n).unwrap();

        sample(&mut tx, 1, union);
        sample(&mut tx, 2, base);
        sample(&mut tx, 3, union);
        let now = origin + SAMPLE_INTERVAL * 2;
        assert_eq!(tx.take_budget(budget(1), now), None, "two samples behind");
        assert_eq!(
            tx.take_budget(budget(2), now),
            Some(origin + SAMPLE_INTERVAL + Duration::from_millis(u64::from(LEASE_MS)))
        );
        assert_eq!(tx.take_budget(budget(2), now), None, "replayed feedback");
        assert!(tx.take_budget(budget(3), now).is_some());
        sample(&mut tx, 4, None);
        sample(&mut tx, 5, base);
        let now = origin + SAMPLE_INTERVAL * 4;
        assert_eq!(tx.take_budget(budget(4), now), None, "demand withdrawn");
        sample(&mut tx, 6, Some(Projection::Whole));
        assert_eq!(
            tx.take_budget(budget(5), now + SAMPLE_INTERVAL),
            None,
            "preceding targeting run"
        );
        sample(&mut tx, 7, base);
        assert!(
            tx.take_budget(budget(7), origin + SAMPLE_INTERVAL * 6)
                .is_some()
        );
        sample(&mut tx, 8, union);
        let expired = origin + SAMPLE_INTERVAL * 7 + Duration::from_millis(u64::from(LEASE_MS));
        assert_eq!(tx.take_budget(budget(8), expired), None, "late reply");
    }

    #[test]
    fn equivalent_viewers_do_not_advance_the_binding_generation() {
        use pulsebeam_core::dd::evidence::TargetSet;
        let now = Instant::now();
        let mut tx = ProjectionTx::default();
        let target = |mask| Projection::from_targets(TargetSet::new(mask).unwrap());
        let both = target(1).union(target(4));
        let mut sent = Vec::new();
        let mut send = |generation: NonZeroU64, demand: Option<Projection>| {
            sent.push((generation.get(), demand.map(Projection::mask)));
            true
        };
        assert!(tx.send_update(now, Some(both), &mut send));
        for _ in 0..64 {
            assert!(tx.send_update(
                now + SAMPLE_INTERVAL,
                Some(both.union(target(1))),
                &mut send
            ));
        }
        assert!(tx.send_update(now + RENEW_AFTER, Some(both), &mut send));
        assert!(tx.send_update(now + RENEW_AFTER, None, &mut send));
        assert!(tx.send_update(now + RENEW_AFTER * 3, None, &mut send));
        assert_eq!(sent, [(1, Some(5)), (2, Some(5)), (3, None)]);
    }

    #[test]
    fn completed_sample_wakes_early_but_backpressure_does_not_spin() {
        let now = Instant::now();
        let mut tx = ProjectionTx {
            budget_until: [Some(now + SAMPLE_LIFETIME), None],
            generation: 1,
            ..Default::default()
        };
        let (reply, receipt) = oneshot::channel();
        tx.step(now, || receipt, |_, _| unreachable!());
        let mut cx = Context::from_waker(std::task::Waker::noop());
        assert!(!tx.poll_delivery(&mut cx));
        reply.send(None).unwrap();
        assert!(tx.poll_delivery(&mut cx));
        tx.step(
            now,
            || unreachable!(),
            |generation, projection| {
                assert_eq!(generation.get(), 2);
                assert_eq!(projection, None);
                false
            },
        );
        assert!(!tx.poll_delivery(&mut cx));
        tx.step(
            now + SAMPLE_INTERVAL,
            || unreachable!(),
            |generation, _| {
                assert_eq!(generation.get(), 2);
                true
            },
        );
        assert!(tx.sample.is_none());
        assert_eq!(tx.budget_until, [None; 2]);
    }
}
