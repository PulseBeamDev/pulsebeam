use core::num::NonZeroUsize;
use std::sync::atomic::Ordering;

use pulsebeam_core::{
    auth::AuthorizationExpiry,
    fabric::cutoff::{Guard, Lease},
};
use pulsebeam_queue as mailbox;
use pulsebeam_runtime::sync::watch;

use super::{ExecutionCommand, ExecutionCompletion, ExecutionDeferral};
use crate::client::policy::ResourceObservation;
use pulsebeam_core::identity::ConnectionId;

const INPUT_FRAMES: usize = 32;
const FACTS: usize = 256;
const COMMANDS: usize = 32;
const READY: u8 = 1;
const FAILED: u8 = 2;
const EXECUTION_STOPPED: u8 = 4;

pub fn describe_metrics() {
    metrics::describe_counter!(
        "native_signaling_handoff_pressure",
        "native signaling send attempts blocked by capacity, by lane"
    );
    metrics::describe_counter!(
        "native_signaling_handoff_failure",
        "terminal native signaling failure events, by lane"
    );
    metrics::describe_histogram!(
        "native_signaling_execution_observation_us",
        metrics::Unit::Microseconds,
        "time per native preparation attempt from start to endpoint completion or deferral observation; excludes unobserved attempts"
    );
}

#[cfg(test)]
mod tests;

#[derive(Debug, PartialEq, Eq)]
pub enum InputStatus {
    Queued,
    Dropped,
    Closed,
}
pub enum Fact {
    Completion(ExecutionCompletion),
    Deferral(ExecutionDeferral),
    Resource(ResourceObservation),
}

// Writers observe the terminal bits and grant expiry independently of endpoint progress.
#[expect(
    clippy::disallowed_types,
    reason = "Independent per-connection readiness bits and wall cutoff, never a multi-atomic snapshot"
)]
struct Readiness {
    state: std::sync::atomic::AtomicU8,
    lease: Lease,
    connection: ConnectionId,
    sender: mailbox::Sender<ConnectionId>,
    endpoint: std::sync::OnceLock<std::task::Waker>,
}

#[expect(
    clippy::disallowed_types,
    reason = "Connection-local wake word shared at endpoint and sink installation, never cloned per packet"
)]
type Signal = std::sync::Arc<Readiness>;

impl Readiness {
    fn wake_endpoint(&self) {
        if let Some(endpoint) = self.endpoint.get() {
            endpoint.wake_by_ref();
        }
    }

    fn execution_stopped(&self) -> bool {
        self.state.load(Ordering::Acquire) & (FAILED | EXECUTION_STOPPED) != 0
    }

    fn notify(&self) -> bool {
        let previous = self.state.fetch_or(READY, Ordering::AcqRel);
        if previous & FAILED != 0 {
            return false;
        }
        if previous & READY != 0 {
            return true;
        }
        if self.sender.try_send(self.connection).is_err() {
            self.lease.revoke();
            if self.state.fetch_or(FAILED, Ordering::AcqRel) & FAILED == 0 {
                metrics::counter!("native_signaling_handoff_failure", "lane" => "readiness")
                    .increment(1);
            }
            return false;
        }
        true
    }

    fn fail(&self) {
        self.lease.revoke();
        let previous = self.state.fetch_or(READY | FAILED, Ordering::AcqRel);
        if previous & READY == 0 {
            let _ = self.sender.try_send(self.connection);
        }
    }

    fn fail_lane(&self, lane: &'static str) {
        self.lease.revoke();
        let previous = self.state.fetch_or(READY | FAILED, Ordering::AcqRel);
        if previous & FAILED == 0 {
            metrics::counter!("native_signaling_handoff_failure", "lane" => lane).increment(1);
        }
        if previous & READY == 0 {
            let _ = self.sender.try_send(self.connection);
        }
    }

    fn failed(&self) -> bool {
        self.state.load(Ordering::Acquire) & FAILED != 0
    }
}

struct DatagramOutput {
    bytes: Vec<u8>,
    terminal: bool,
}

type Grant = (u64, AuthorizationExpiry);

pub struct ControllerHandoff {
    grant: watch::Sender<Grant>,
    datagrams: mailbox::Receiver<Vec<u8>>,
    facts: mailbox::Receiver<Fact>,
    commands: mailbox::Sender<ExecutionCommand>,
    datagram_output: mailbox::Sender<DatagramOutput>,
    next_datagram: Option<Vec<u8>>,
    next_fact: Option<Fact>,
    signal: Signal,
}

pub struct EndpointHandoff {
    grant: watch::Receiver<Grant>,
    datagrams: mailbox::Sender<Vec<u8>>,
    facts: mailbox::Sender<Fact>,
    commands: mailbox::Receiver<ExecutionCommand>,
    datagram_output: mailbox::Receiver<DatagramOutput>,
    next_command: Option<ExecutionCommand>,
    signal: Signal,
}

pub fn pair(
    connection: ConnectionId,
    readiness: mailbox::Sender<ConnectionId>,
    expiry: AuthorizationExpiry,
) -> (ControllerHandoff, EndpointHandoff) {
    let capacity = const { NonZeroUsize::new(INPUT_FRAMES).unwrap() };
    let (datagram_tx, datagram_rx) = mailbox::bounded(capacity);
    let (facts_tx, facts_rx) = mailbox::bounded(const { NonZeroUsize::new(FACTS).unwrap() });
    let (commands_tx, commands_rx) =
        mailbox::bounded(const { NonZeroUsize::new(COMMANDS).unwrap() });
    let (datagram_output_tx, datagram_output_rx) = mailbox::bounded(NonZeroUsize::MIN);
    let signal = Signal::new(Readiness {
        state: 0.into(),
        lease: Lease::new(expiry),
        connection,
        sender: readiness,
        endpoint: Default::default(),
    });
    let (grant_tx, grant_rx) = watch::channel((1, expiry));
    let controller = ControllerHandoff {
        grant: grant_tx,
        datagrams: datagram_rx,
        facts: facts_rx,
        commands: commands_tx,
        datagram_output: datagram_output_tx,
        next_datagram: None,
        next_fact: None,
        signal: signal.clone(),
    };
    let endpoint = EndpointHandoff {
        grant: grant_rx,
        datagrams: datagram_tx,
        facts: facts_tx,
        commands: commands_rx,
        datagram_output: datagram_output_rx,
        next_command: None,
        signal,
    };
    (controller, endpoint)
}

impl ControllerHandoff {
    pub fn replace_grant(&self, revision: u64, expiry: AuthorizationExpiry) {
        if self.grant.send_if_modified(|current| {
            if current.0 >= revision {
                return false;
            }
            if !self.signal.lease.renew(expiry) {
                return false;
            }
            *current = (revision, expiry);
            true
        }) {
            self.signal.wake_endpoint();
        }
    }

    pub fn stop_execution(&self) {
        self.signal.lease.revoke();
        self.signal
            .state
            .fetch_or(EXECUTION_STOPPED, Ordering::AcqRel);
        self.signal.wake_endpoint();
    }

    pub fn stop(&self) {
        self.signal.fail();
        self.signal.wake_endpoint();
    }

    pub fn selector_wake(&self) -> impl Fn() + Send + 'static + use<> {
        let signal = self.signal.clone();
        move || {
            signal.notify();
        }
    }

    pub fn schedule(&self) -> bool {
        self.signal.notify()
    }

    pub fn datagram(&mut self) -> Option<Vec<u8>> {
        self.next_datagram
            .take()
            .or_else(|| self.datagrams.try_recv().ok())
    }

    pub(super) fn datagram_pending(&self) -> bool {
        self.next_datagram.is_some()
    }

    pub fn fact(&mut self) -> Option<Fact> {
        self.next_fact.take().or_else(|| self.facts.try_recv().ok())
    }

    pub fn command(&self, command: ExecutionCommand) -> Result<(), ExecutionCommand> {
        if self.signal.execution_stopped() {
            return Err(command);
        }
        self.commands
            .try_send(command)
            .map_err(|error| match error {
                mailbox::TrySendError::Full(command) => {
                    metrics::counter!("native_signaling_handoff_pressure", "lane" => "command")
                        .increment(1);
                    command
                }
                mailbox::TrySendError::Closed(command) => command,
            })?;
        self.signal.wake_endpoint();
        Ok(())
    }

    pub fn output_datagram(&self, bytes: Vec<u8>) -> bool {
        if self.failed()
            || bytes.is_empty()
            || bytes.len() > pulsebeam_proto::state::datagram::MAX_CONTROL_BYTES
        {
            return false;
        }
        let output = DatagramOutput {
            bytes,
            terminal: self.signal.state.load(Ordering::Acquire) & EXECUTION_STOPPED != 0,
        };
        if self.datagram_output.try_send(output).is_err() {
            return false;
        }
        self.signal.wake_endpoint();
        true
    }

    pub fn failed(&self) -> bool {
        self.signal.failed()
    }

    // Clear before peeking: a concurrent producer either wakes us or leaves work we reschedule.
    pub fn rearm(&mut self) -> bool {
        self.rearm_for(true)
    }

    pub fn rearm_for(&mut self, input_ready: bool) -> bool {
        self.signal.state.fetch_and(!READY, Ordering::AcqRel);
        self.next_fact = self.fact();
        self.next_datagram = self.datagram();
        if self.next_fact.is_some() || (input_ready && self.next_datagram.is_some()) {
            self.signal.notify()
        } else {
            !self.failed()
        }
    }
}

impl std::fmt::Debug for EndpointHandoff {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EndpointHandoff").finish_non_exhaustive()
    }
}

impl EndpointHandoff {
    pub fn grant_update(&mut self) -> Option<Grant> {
        if !self.grant.has_changed().unwrap_or(false) || self.execution_stopped() {
            return None;
        }
        Some(*self.grant.borrow_and_update())
    }

    // The first turn drains anything queued before the endpoint was installed.
    pub fn bind_wake(&self, wake: &std::task::Waker) {
        assert!(self.signal.endpoint.set(wake.clone()).is_ok());
    }

    pub fn execution_guard(&self) -> Guard {
        self.signal.lease.guard()
    }

    pub fn execution_stopped(&self) -> bool {
        self.signal.execution_stopped()
    }

    pub fn commands_pending(&mut self) -> bool {
        if self.execution_stopped() {
            self.next_command = None;
            return false;
        }
        if self.next_command.is_none() {
            self.next_command = self.receive_command();
        }
        self.next_command.is_some()
    }

    // Control datagrams may be lost. A full input lane drops the datagram
    // without disturbing execution facts or unrelated resources.
    #[must_use]
    pub fn input_datagram(&self, bytes: &[u8]) -> InputStatus {
        if !bytes.is_empty()
            && bytes.len() <= pulsebeam_proto::state::datagram::MAX_CONTROL_BYTES
            && self.datagrams.try_send(bytes.to_vec()).is_ok()
        {
            if self.signal.notify() {
                InputStatus::Queued
            } else {
                InputStatus::Closed
            }
        } else if self.failed() {
            InputStatus::Closed
        } else {
            InputStatus::Dropped
        }
    }

    #[must_use]
    pub fn fact(&self, fact: Fact) -> bool {
        if self.facts.try_send(fact).is_err() {
            self.signal.fail_lane("fact");
            return false;
        }
        self.signal.notify()
    }

    pub fn command(&mut self) -> Option<ExecutionCommand> {
        if self.execution_stopped() {
            self.next_command = None;
            return None;
        }
        self.next_command.take().or_else(|| self.receive_command())
    }

    fn receive_command(&mut self) -> Option<ExecutionCommand> {
        let command = self.commands.try_recv().ok()?;
        // Capacity readiness, not an execution acknowledgement or success observation.
        self.signal.notify();
        Some(command)
    }

    pub fn output_datagram(&mut self) -> Option<Vec<u8>> {
        if self.failed() {
            return None;
        }
        let output = self.datagram_output.try_recv().ok()?;
        if !output.terminal && self.execution_stopped() {
            // The stale reply may have occupied the terminal notice's only slot.
            self.signal.notify();
            return None;
        }
        Some(output.bytes)
    }

    pub fn failed(&self) -> bool {
        self.signal.failed()
    }
}
