use std::{num::NonZeroU64, rc::Rc};

use pulsebeam_runtime::time::Instant;

use crate::{
    distribution::{Id, Subscriber},
    media::fanout::{
        BranchAuthority, DataHandoff, DataOffer, DataReceipt, DataWrite, FabricBranchHandle,
        RtpOffer, RtpReceipt,
    },
};

use super::{Residence, ResidentSource, SourceState, WorkerMedia};

#[derive(Clone, Copy, PartialEq, Eq)]
struct Scope {
    residence: Residence,
    installation: Id,
    branch: FabricBranchHandle,
    subscriber: Subscriber,
}

/// A capability for one installed branch. It can travel with an endpoint,
/// but only resolves data on the worker where that exact branch exists.
#[derive(Clone)]
pub struct ReadPort {
    scope: Scope,
    authority: BranchAuthority,
}

/// A short local view. Keeping it alive does not extend branch authority.
pub struct LocalReader {
    port: ReadPort,
    state: SourceState,
}

pub struct ReadReceipt<R> {
    scope: Scope,
    receipt: R,
}

impl ResidentSource {
    pub fn read_port(
        &self,
        branch: FabricBranchHandle,
        subscriber: Subscriber,
    ) -> Option<ReadPort> {
        if self.space.is_some_and(|space| space != subscriber.space()) {
            return None;
        }
        let authority = self.write().branch_authority(branch, subscriber)?;
        Some(ReadPort {
            scope: Scope {
                residence: self.residence,
                installation: self.installation,
                branch,
                subscriber,
            },
            authority,
        })
    }

    pub fn local_reader(
        &self,
        branch: FabricBranchHandle,
        subscriber: Subscriber,
    ) -> Option<LocalReader> {
        Some(LocalReader {
            port: self.read_port(branch, subscriber)?,
            state: Rc::clone(&self.state),
        })
    }

    pub fn resolve_reader(
        &self,
        port: &ReadPort,
        branch: FabricBranchHandle,
        subscriber: Subscriber,
    ) -> Option<LocalReader> {
        let scope = port.scope;
        if scope.installation != self.installation
            || scope.branch != branch
            || scope.subscriber != subscriber
            || self.space.is_some_and(|space| space != subscriber.space())
            || !port.authority.is_live()
        {
            return None;
        }
        Some(LocalReader {
            port: port.clone(),
            state: Rc::clone(&self.state),
        })
    }

    fn owns<R>(&self, receipt: &ReadReceipt<R>) -> bool {
        let scope = receipt.scope;
        scope.installation == self.installation
            && self
                .space
                .is_none_or(|space| scope.subscriber.space() == space)
    }

    pub fn accept_reader_rtp(&self, receipt: ReadReceipt<RtpReceipt>) -> bool {
        self.owns(&receipt) && self.write().accept_rtp(receipt.receipt)
    }

    pub fn discard_whole_reader_rtp(&self, receipt: ReadReceipt<RtpReceipt>) -> bool {
        self.owns(&receipt) && self.write().discard_whole_rtp(receipt.receipt)
    }

    pub fn settle_reader_data(
        &self,
        receipt: ReadReceipt<DataReceipt>,
        now: Instant,
        outcome: DataWrite,
    ) -> Option<DataHandoff> {
        self.owns(&receipt).then_some(())?;
        self.write().settle_data(receipt.receipt, now, outcome)
    }
}

impl ReadPort {
    pub fn local(&self) -> Option<LocalReader> {
        if !self.authority.is_live() {
            return None;
        }
        let worker = WorkerMedia::current().ok()?;
        let sources = worker.0.borrow();
        let installed = sources.get(&self.scope.residence)?;
        if installed.installation != self.scope.installation {
            return None;
        }
        let state = Rc::clone(&installed.state);
        Some(LocalReader {
            port: self.clone(),
            state,
        })
    }
}

impl LocalReader {
    pub fn authority(&self) -> BranchAuthority {
        self.port.authority.clone()
    }

    pub fn prepare_rtp<T>(
        &self,
        now: Instant,
        permits: impl Fn(Option<NonZeroU64>) -> bool,
        project: impl FnOnce(RtpOffer<'_>) -> T,
    ) -> Option<(T, ReadReceipt<RtpReceipt>)> {
        let scope = self.port.scope;
        self.port.authority.is_live().then_some(())?;
        let mut fanout = self.state.borrow_mut();
        let (offer, admission) =
            fanout.prepare_rtp(now, scope.branch, scope.subscriber, permits)?;
        Some((
            project(offer),
            ReadReceipt {
                scope,
                receipt: admission.into_receipt(),
            },
        ))
    }

    pub fn prepare_data<T>(
        &self,
        now: Instant,
        incarnation: Option<NonZeroU64>,
        permits: impl Fn(Option<NonZeroU64>) -> bool,
        project: impl FnOnce(DataOffer<'_>) -> T,
    ) -> Option<(T, ReadReceipt<DataReceipt>)> {
        let scope = self.port.scope;
        self.port.authority.is_live().then_some(())?;
        let mut fanout = self.state.borrow_mut();
        let (offer, admission) =
            fanout.prepare_data(now, scope.branch, scope.subscriber, incarnation, permits)?;
        Some((
            project(offer),
            ReadReceipt {
                scope,
                receipt: admission.into_receipt(),
            },
        ))
    }

    fn owns<R>(&self, receipt: &ReadReceipt<R>) -> bool {
        self.port.authority.is_live() && self.port.scope == receipt.scope
    }

    pub fn accept_rtp(&self, receipt: ReadReceipt<RtpReceipt>) -> bool {
        self.owns(&receipt) && self.state.borrow_mut().accept_rtp(receipt.receipt)
    }

    pub fn discard_whole_rtp(&self, receipt: ReadReceipt<RtpReceipt>) -> bool {
        self.owns(&receipt) && self.state.borrow_mut().discard_whole_rtp(receipt.receipt)
    }

    pub fn settle_data(
        &self,
        receipt: ReadReceipt<DataReceipt>,
        now: Instant,
        outcome: DataWrite,
    ) -> Option<DataHandoff> {
        self.owns(&receipt).then_some(())?;
        self.state
            .borrow_mut()
            .settle_data(receipt.receipt, now, outcome)
    }
}
