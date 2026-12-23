//! Trusted, boot-scoped operations on the control thread. Tenant registration
//! pressure cannot prevent an operator from fencing a path or credential.
use super::{Event, Host, Id, Input, Withdrawal};
use crate::cluster::{config::MAX_DER_BYTES, fabric::provision::Loaded};
use anyhow::{Context, Result, ensure};
use pulsebeam_runtime::sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot};
use rustls::pki_types::CertificateDer;
use std::cell::Cell;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PathStatus {
    pub authorized: bool,
    pub connected: bool,
    /// The breaker on this direction needs operator verification, even after TLS reconnects.
    pub needs_requalification: bool,
    pub withdrawal: Option<Withdrawal>,
}

type Reply<T> = oneshot::Sender<Result<T>>;

enum Request {
    Status(u64, u64, Reply<PathStatus>),
    Disable(u64, u64, Reply<Withdrawal>),
    Restore(Withdrawal, u16, u16, Reply<()>),
    Costs(u64, Box<[(u64, u16)]>, Reply<()>),
    Revoke(Id, Reply<()>),
    Replace(Id, CertificateDer<'static>, Box<[Loaded]>, Reply<()>),
}

// The two slots share FIFO order. Ordinary work must present a credit,
// so even concurrent submissions leave room for a withdrawal.
type Pending = (Request, Option<OwnedSemaphorePermit>);

#[allow(
    clippy::disallowed_types,
    reason = "one admission credit shared by trusted administrative callers, never on the packet path"
)]
type Credit = std::sync::Arc<Semaphore>;

#[derive(Clone)]
pub struct Operator {
    requests: mpsc::Sender<Pending>,
    ordinary: Credit,
    links: usize,
}

impl Operator {
    async fn submit<T>(&self, request: impl FnOnce(Reply<T>) -> Request) -> Result<T> {
        let (reply, result) = oneshot::channel();
        let operation = request(reply);
        let credit = match operation {
            Request::Disable(..) | Request::Revoke(..) => None,
            _ => Some(
                self.ordinary
                    .clone()
                    .try_acquire_owned()
                    .context("Fabric operator busy")?,
            ),
        };
        self.requests
            .try_send((operation, credit))
            .map_err(|error| match error {
                mpsc::error::TrySendError::Closed(_) => anyhow::anyhow!("Fabric operator stopped"),
                mpsc::error::TrySendError::Full(_) => anyhow::anyhow!("Fabric operator busy"),
            })?;
        result.await.context("Fabric operator stopped")?
    }

    pub async fn status(&self, local: u64, remote: u64) -> Result<PathStatus> {
        self.submit(|reply| Request::Status(local, remote, reply))
            .await
    }

    pub async fn disable(&self, local: u64, remote: u64) -> Result<Withdrawal> {
        self.submit(|reply| Request::Disable(local, remote, reply))
            .await
    }

    /// Only submit newly verified directional UDP payload ceilings.
    pub async fn restore(&self, ticket: Withdrawal, outbound: u16, inbound: u16) -> Result<()> {
        self.submit(|reply| Request::Restore(ticket, outbound, inbound, reply))
            .await
    }

    pub async fn costs(&self, local: u64, offers: &[(u64, u16)]) -> Result<()> {
        ensure!(offers.len() <= self.links, "oversized Fabric cost update");
        self.submit(|reply| Request::Costs(local, offers.into(), reply))
            .await
    }

    pub async fn revoke(&self, id: Id) -> Result<()> {
        self.submit(|reply| Request::Revoke(id, reply)).await
    }

    /// Load local keys off the reactor before submitting the new peer pin.
    pub async fn replace_credential(
        &self,
        id: Id,
        leaf: CertificateDer<'static>,
        credentials: Vec<Loaded>,
    ) -> Result<()> {
        ensure!(
            u64::try_from(leaf.len())? <= MAX_DER_BYTES && credentials.len() <= self.links,
            "oversized Fabric credential update"
        );
        self.submit(|reply| Request::Replace(id, leaf, credentials.into_boxed_slice(), reply))
            .await
    }
}

pub(super) struct Queue {
    operator: Operator,
    receiver: Cell<Option<mpsc::Receiver<Pending>>>,
}

impl Queue {
    pub(super) fn new(links: usize) -> Self {
        let (requests, receiver) = mpsc::channel(2);
        Self {
            operator: Operator {
                requests,
                links,
                ordinary: Credit::new(Semaphore::new(1)),
            },
            receiver: Cell::new(Some(receiver)),
        }
    }
}

impl Host {
    pub fn operator(&self) -> Operator {
        self.operations.operator.clone()
    }

    fn path_status(&self, local: u64, remote: u64) -> Result<PathStatus> {
        let link = self
            .links
            .get(&(local, remote))
            .context("unknown Fabric neighbor")?;
        let router = self.routers.get(&local).context("unknown local router")?;
        let state = link.state.borrow();
        let router = router.borrow();
        Ok(PathStatus {
            authorized: state.authorized.is_some(),
            connected: router.region().session(remote).is_some(),
            needs_requalification: router.demands().needs_requalification(remote),
            withdrawal: state.withdrawal,
        })
    }

    pub(super) fn drive_operator(
        &self,
        mut emit: impl FnMut(u64, Event<'_>),
    ) -> Result<impl Future<Output = Result<()>>> {
        let mut requests = self
            .operations
            .receiver
            .take()
            .context("Fabric operator already started")?;
        Ok(async move {
            while let Some((request, credit)) = requests.recv().await {
                drop(credit);
                // Submission commits the request even if its caller drops the reply.
                match request {
                    Request::Status(local, remote, reply) => {
                        let _ = reply.send(self.path_status(local, remote));
                    }
                    Request::Disable(local, remote, reply) => {
                        let _ = reply.send(self.disable(local, remote, &mut emit));
                    }
                    Request::Restore(ticket, outbound, inbound, reply) => {
                        let _ = reply.send(self.restore(ticket, outbound, inbound, &mut emit));
                    }
                    Request::Costs(local, offers, reply) => {
                        let _ = reply.send(
                            self.submit(local, Input::Costs(&offers), &mut emit)
                                .map_err(|error| anyhow::anyhow!("Fabric costs: {error:?}")),
                        );
                    }
                    Request::Revoke(id, reply) => {
                        let _ = reply.send(self.revoke(id, &mut emit));
                    }
                    Request::Replace(id, leaf, credentials, reply) => {
                        let _ = reply.send(self.replace_credential(id, leaf, &credentials));
                    }
                }
                pulsebeam_runtime::task::yield_now().await;
            }
            anyhow::bail!("Fabric operator closed")
        })
    }
}
