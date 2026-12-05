use std::{
    future::Future,
    io,
    num::NonZeroUsize,
    pin::{Pin, pin},
    task::{Context, Poll},
};

use pulsebeam_queue as mailbox;
use pulsebeam_runtime::{
    rt::{
        IngressInbox, IngressRead, ManagedIo, RunnableJoin, RunnableRegistrar, Service, UdpPort,
        UdpWritePort,
    },
    sync::{CancellationToken, OwnedSemaphorePermit, Semaphore},
    time::Instant,
};

use crate::{
    control::controller::ControllerCommand,
    native_quic::owner::{Channels, FabricRequest, Owner},
    native_quic::projection::OutputAuthority,
    participant::batcher::Handoff,
    route::RoutePartition,
    socket_ingress::{SocketAddress, SocketInput},
};

use super::{
    Bootstrap, ConnectionHandle, MAX_CONNECTIONS, MAX_PRE_ADMISSION, Started,
    lifetimes::{Associations, RetiredAssociation},
};

const INPUT_BUDGET: usize = 32;
const START_CAPACITY: NonZeroUsize = NonZeroUsize::new(MAX_PRE_ADMISSION).unwrap();

#[expect(
    clippy::disallowed_types,
    reason = "admissions return listener credits across a bounded ownership transfer"
)]
type AdmissionCounter = std::sync::Arc<Semaphore>;

struct AdmissionPool {
    active: AdmissionCounter,
    pending: AdmissionCounter,
}

impl AdmissionPool {
    fn new(active: usize, pending: usize) -> Self {
        Self {
            active: AdmissionCounter::new(Semaphore::new(active)),
            pending: AdmissionCounter::new(Semaphore::new(pending)),
        }
    }

    fn reserve(&self) -> Option<Admission> {
        let pre_admission = self.pending.clone().try_acquire_owned().ok()?;
        let resident = self.active.clone().try_acquire_owned().ok()?;
        Some(Admission {
            _resident: resident,
            pre_admission: Some(pre_admission),
        })
    }
}

pub(crate) struct Admission {
    _resident: OwnedSemaphorePermit,
    pre_admission: Option<OwnedSemaphorePermit>,
}

impl Admission {
    pub(crate) fn admit(&mut self) {
        self.pre_admission = None;
    }

    #[cfg(test)]
    pub(crate) fn fixture() -> Self {
        let mut admission = AdmissionPool::new(1, 1).reserve().unwrap();
        admission.admit();
        admission
    }
}

pub(crate) struct NativeStart {
    pub(crate) handle: ConnectionHandle,
    pub(crate) channels: Channels,
    #[cfg(feature = "sim")]
    pub(crate) resident_id: usize,
    pub(crate) admission: Admission,
}

pub(crate) struct Residents {
    pub(crate) home: RoutePartition,
    pub(crate) worker: usize,
    pub(crate) registrar: RunnableRegistrar,
    pub(crate) writer: UdpWritePort<Handoff>,
    pub(crate) controller: mailbox::Sender<ControllerCommand>,
    pub(crate) fabric: mailbox::Sender<FabricRequest>,
}

impl Residents {
    fn launch(
        &self,
        started: Started<OutputAuthority>,
        admission: Admission,
        now: Instant,
    ) -> Option<(NativeStart, RunnableJoin)> {
        let Started(handle, ref aliases, _) = started;
        let inbox = aliases.binding().ingress().install_inbox().ok()?;
        if !aliases.publish_initial(now) {
            return None;
        }
        let (channels, owner) = Owner::pair(
            started,
            self.fabric.clone(),
            inbox,
            self.writer.clone(),
            self.home,
            self.controller.clone(),
        );
        let registered = self.registrar.try_register_on(self.worker, owner).ok()?;
        Some((
            NativeStart {
                handle,
                channels,
                #[cfg(feature = "sim")]
                resident_id: registered.id(),
                admission,
            },
            registered.into_join(),
        ))
    }
}

pub(crate) struct SocketService {
    bootstrap: Bootstrap,
    socket: UdpPort,
    ingress: Option<IngressInbox<SocketInput>>,
    admission_stopped: Pin<Box<dyn Future<Output = ()> + Send>>,
    starts: mailbox::Sender<NativeStart>,
    lifetimes: Associations,
    admissions: AdmissionPool,
    residents: Residents,
}

impl SocketService {
    pub(crate) fn attach(
        bootstrap: Bootstrap,
        socket: UdpPort,
        address: &SocketAddress,
        residents: Residents,
        shutdown: CancellationToken,
    ) -> io::Result<(Self, NativeLifecycle)> {
        let ingress = address.install_inbox()?;
        let (starts, accepted) = mailbox::bounded(START_CAPACITY);
        let (lifetimes, retired) = Associations::new();
        Ok((
            Self {
                bootstrap,
                socket,
                ingress: Some(ingress),
                admission_stopped: Box::pin(shutdown.cancelled_owned()),
                starts,
                lifetimes,
                admissions: AdmissionPool::new(MAX_CONNECTIONS, MAX_PRE_ADMISSION),
                residents,
            },
            NativeLifecycle {
                starts: accepted,
                retired,
            },
        ))
    }
}

pub(crate) struct NativeLifecycle {
    pub(crate) starts: mailbox::Receiver<NativeStart>,
    pub(crate) retired: mailbox::Receiver<RetiredAssociation>,
}

impl Service for SocketService {
    fn poll_service(&mut self, io: &mut ManagedIo, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let mut again = self.lifetimes.poll(cx)?;
        if self.ingress.is_some() && self.admission_stopped.as_mut().poll(cx).is_ready() {
            // Stop accepting new associations but keep watching exact exits.
            self.ingress = None;
        }
        let Some(ingress) = &mut self.ingress else {
            let _ = io.poll_deadline(cx, None);
            if again {
                io.yield_after_tick(cx);
            }
            return Poll::Pending;
        };
        let mut budget = INPUT_BUDGET;
        while budget != 0 {
            let receive = pin!(ingress.recv()).poll(cx);
            let next = match receive {
                Poll::Pending => break,
                Poll::Ready(None) => {
                    self.ingress = None;
                    break;
                }
                Poll::Ready(Some(next)) => next,
            };
            budget = budget.saturating_sub(1);
            let IngressRead::Ready(
                recipient,
                SocketInput::Native {
                    target,
                    datagram,
                    #[cfg(feature = "sim")]
                    socket,
                },
            ) = next
            else {
                continue;
            };
            #[cfg(feature = "sim")]
            if socket != self.residents.home {
                crate::sim_metrics::record_routing_counter("quic_wrong_ingress_received");
            }
            let Some(admission) = self.admissions.reserve() else {
                continue;
            };
            let now = Instant::now();
            if let Some(started) =
                self.bootstrap
                    .receive(recipient, target, datagram.as_received(), now, true)
                && let Some((start, join)) = self.residents.launch(started, admission, now)
            {
                let handle = start.handle;
                let output = start.channels.frontier.clone();
                match self.starts.try_send(start) {
                    Ok(()) => {
                        self.lifetimes.track(handle, join, output);
                        again = true;
                    }
                    Err(mailbox::TrySendError::Closed(_)) => return Poll::Ready(Ok(())),
                    Err(mailbox::TrySendError::Full(_)) => {
                        return Poll::Ready(Err(io::Error::other(
                            "QUIC start exceeded its pre-admission credit",
                        )));
                    }
                }
            }
        }
        self.bootstrap
            .flush_reply(Instant::now(), |source, peer, payload| {
                self.socket.submit_bootstrap(source, peer, payload)
            })?;
        again |= budget == 0;
        if self.bootstrap.wants_write() {
            if let Poll::Ready(writable) = self.socket.poll_writable(cx) {
                writable?;
                again = true;
            }
            again |= io.poll_deadline(cx, self.bootstrap.deadline()).is_ready();
        } else {
            let _ = io.poll_deadline(cx, None);
        }
        if again {
            io.yield_after_tick(cx);
        }
        Poll::Pending
    }
}

#[cfg(test)]
mod tests {
    use super::AdmissionPool;

    #[test]
    fn admission_releases_pending_credit_without_releasing_the_live_slot() {
        let pool = AdmissionPool::new(2, 1);
        let mut first = pool.reserve().unwrap();
        assert!(pool.reserve().is_none());
        first.admit();
        let mut second = pool.reserve().unwrap();
        second.admit();
        assert!(pool.reserve().is_none());

        drop(first);
        // The failed live reservation did not consume the pending slot.
        let abandoned = pool.reserve().unwrap();
        drop(abandoned);
        assert!(pool.reserve().is_some());
    }
}
