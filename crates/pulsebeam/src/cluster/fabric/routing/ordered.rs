//! Deliver a projection in order or synchronously remove the failed session.
//! A new TLS generation never inherits the old generation's pending output.
use super::super::{
    provision::Adjacency,
    session::{Renew, Session},
};
use super::udp::Endpoint;
use super::{Body, Error, Input, Lease, Output, Routing, SessionLimits, Updates, demand};
use pulsebeam_runtime::sync::{mpsc, oneshot};
use std::{cell::RefCell, collections::VecDeque, num::NonZeroU16, rc::Rc};

pub(super) struct Writer {
    output: mpsc::Sender<Body>,
    // Drop wakes the session even when its current TLS write is blocked.
    renew: oneshot::Sender<()>,
}
impl Writer {
    pub(super) fn new(limit: NonZeroU16) -> (Self, mpsc::Receiver<Body>, oneshot::Receiver<()>) {
        // One extra slot for an ordered withdrawal, never a priority lane.
        let (output, rx) = mpsc::channel(usize::from(limit.get()).saturating_add(1));
        let (live, closed) = oneshot::channel();
        (
            Self {
                output,
                renew: live,
            },
            rx,
            closed,
        )
    }
    pub(super) fn replace(self) {
        let _ = self.renew.send(());
    }
    fn enqueue(&self, body: Body) -> bool {
        let withdrawal = match &body {
            Body::Interest(i) => !i.present,
            Body::Declare(d) => !d.present,
            Body::Demand(d) => d.selection == 0,
            _ => false,
        };
        (withdrawal || self.output.capacity() > 1) && self.output.try_send(body).is_ok()
    }
}

impl Routing {
    /// Local and gateway entry point when driving authenticated sessions.
    pub fn submit(&mut self, input: Input<'_>) -> Result<Updates, Error> {
        let updates = self.apply(input)?;
        self.dispatch(updates)
    }
    pub fn dispatch(&mut self, updates: Updates) -> Result<Updates, Error> {
        let mut pending = VecDeque::from(updates.0);
        let mut delivered = Updates::default();
        while let Some(output) = pending.pop_front() {
            let failed = match output {
                Output::Refused(handle) => {
                    pending.extend(self.apply(Input::Release(handle))?.0);
                    delivered.0.push(Output::Refused(handle));
                    continue;
                }
                Output::Record(key, body) => {
                    if !self.sessions.contains_key(&key) {
                        continue;
                    }
                    if self
                        .writers
                        .get(&key)
                        .is_some_and(|writer| writer.enqueue(body))
                    {
                        continue;
                    }
                    delivered.0.push(Output::Overflow(key));
                    key
                }
                Output::Fence(
                    error @ (demand::Error::Media(key, _) | demand::Error::Missing(key)),
                ) => {
                    delivered.0.push(Output::Fence(error));
                    key
                }
                other => {
                    delivered.0.push(other);
                    continue;
                }
            };
            // Preserve ordering for surviving neighbors. Each cascading failure
            // removes a distinct generation before we process its withdrawals.
            pending.extend(self.apply(Input::Disconnected(failed))?.0);
        }
        Ok(delivered)
    }

    pub async fn maintain(
        owner: &RefCell<Self>,
        adjacency: &Adjacency,
        limit: NonZeroU16,
        mut emit: impl FnMut(Result<Updates, Error>),
    ) -> anyhow::Result<()> {
        let endpoint = Rc::new(Endpoint::bind(adjacency).await?);
        adjacency
            .maintain(async |session, limits| {
                Self::serve(owner, session, limits, limit, &endpoint, &mut emit).await
            })
            .await
    }

    async fn serve(
        owner: &RefCell<Self>,
        mut session: Session,
        limits: SessionLimits,
        limit: NonZeroU16,
        endpoint: &Rc<Endpoint>,
        emit: impl FnMut(Result<Updates, Error>),
    ) -> anyhow::Result<()> {
        let policy = session.policy();
        let peer = policy.peer.id.get();
        let association = session
            .association(limits.active_ssrcs, limits.epoch_ssrcs, limits.reporting)?
            .with_egress(limits.egress);
        endpoint.expires.set(session.expires);
        let (writer, output, mut closed) = Writer::new(limit);
        let (key, updates) = {
            let mut router = owner.borrow_mut();
            anyhow::ensure!(
                policy.local.id.get() == router.region.local().owner
                    && policy.ceiling == router.budget,
                "Fabric local policy mismatch"
            );
            let (key, updates) = router
                .attach(peer, limits.cost, association)
                .map_err(|e| anyhow::anyhow!("Fabric activation: {e:?}"))?;
            router.writers.insert(key, writer);
            router.endpoints.insert(key, endpoint.clone());
            (key, updates)
        };
        let live = metrics::gauge!("pulsebeam_fabric_sessions_live");
        live.increment(1.0);
        let mut lease = Lease {
            owner,
            key,
            live,
            emit,
        };
        // The lease must already exist if projection or replay fails.
        let initial = {
            let mut router = owner.borrow_mut();
            router
                .replay(updates)
                .and_then(|batch| router.dispatch(batch))
                .map_err(|e| anyhow::anyhow!("Fabric replay: {e:?}"))?
        };
        (lease.emit)(Ok(initial));
        let emit = RefCell::new(&mut lease.emit);
        let run = session.run(output, |body| {
            let updates = owner
                .borrow_mut()
                .submit(Input::Record(key, body))
                .map_err(|e| anyhow::anyhow!("Fabric input: {e:?}"))?;
            (emit.borrow_mut())(Ok(updates));
            anyhow::ensure!(
                owner.borrow().writers.contains_key(&key),
                "Fabric output fenced"
            );
            Ok(())
        });
        let result = pulsebeam_runtime::select! {
            biased;
            reason = &mut closed => {
                endpoint.check_path()?;
                if reason.is_ok() {
                    return Err(Renew.into());
                }
                anyhow::bail!("Fabric ordered output fenced (limit {limit})");
            }
            result=run=>result,
            result=endpoint.drive(owner,key,|updates|(emit.borrow_mut())(Ok(updates)))=>result,
        };
        // A simultaneous key rollover or EOF cannot requalify a failed path.
        endpoint.check_path()?;
        // Either driver can retire the writer in the same poll that returns
        // its error. Check both the retired and still-attached cases.
        if closed.try_recv().is_ok()
            || owner
                .borrow()
                .sessions
                .get(&key)
                .is_some_and(super::Association::exhausted)
        {
            return Err(Renew.into());
        }
        result
    }
}
