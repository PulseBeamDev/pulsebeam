use crate::{ffi, provider_panic::catch_provider};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RtcEventKind {
    AlrState,
    RouteChange,
    AudioReceiveStreamConfig,
    AudioSendStreamConfig,
    BweUpdateDelayBased,
    BweUpdateLossBased,
    BweUpdateScream,
    DtlsTransportState,
    DtlsWritableState,
    IceCandidatePairConfig,
    IceCandidatePair,
    ProbeClusterCreated,
    ProbeResultFailure,
    ProbeResultSuccess,
    RtcpPacketIncoming,
    RtcpPacketOutgoing,
    RtpPacketIncoming,
    RtpPacketOutgoing,
    VideoSendStreamConfig,
    Unknown(u32),
}

/// The SDK owns this event for the duration of the log callback.
pub struct RtcEvent<'a> {
    native: &'a ffi::NativeRtcEvent,
}

impl RtcEvent<'_> {
    pub fn kind(&self) -> RtcEventKind {
        match ffi::rtc_event_kind(self.native) {
            0 => RtcEventKind::AlrState,
            1 => RtcEventKind::RouteChange,
            5 => RtcEventKind::AudioReceiveStreamConfig,
            6 => RtcEventKind::AudioSendStreamConfig,
            7 => RtcEventKind::BweUpdateDelayBased,
            8 => RtcEventKind::BweUpdateLossBased,
            9 => RtcEventKind::BweUpdateScream,
            10 => RtcEventKind::DtlsTransportState,
            11 => RtcEventKind::DtlsWritableState,
            12 => RtcEventKind::IceCandidatePairConfig,
            13 => RtcEventKind::IceCandidatePair,
            14 => RtcEventKind::ProbeClusterCreated,
            15 => RtcEventKind::ProbeResultFailure,
            16 => RtcEventKind::ProbeResultSuccess,
            17 => RtcEventKind::RtcpPacketIncoming,
            18 => RtcEventKind::RtcpPacketOutgoing,
            19 => RtcEventKind::RtpPacketIncoming,
            20 => RtcEventKind::RtpPacketOutgoing,
            22 => RtcEventKind::VideoSendStreamConfig,
            other => RtcEventKind::Unknown(other),
        }
    }
    /// Copy just the diagnostic values needed beyond this callback.
    pub fn data(&self) -> crate::RtcEventData {
        crate::RtcEventData::from_native(self.kind(), ffi::rtc_event_payload(self.native))
    }

    pub fn timestamp_us(&self) -> i64 {
        ffi::rtc_event_timestamp_us(self.native)
    }
}

/// Read-only copy of the SDK creation context, without queue or driver access.
pub struct EventLogEnvironment(cxx::UniquePtr<ffi::NativeEnvironment>);

// SAFETY: WebRTC environments are thread-safe shared values. Managed copies
// hold a retirement ticket, not the affine driver itself.
unsafe impl Send for EventLogEnvironment {}
// SAFETY: only immutable SDK reads are exposed.
unsafe impl Sync for EventLogEnvironment {}
impl Clone for EventLogEnvironment {
    fn clone(&self) -> Self {
        Self(ffi::clone_environment(&self.0))
    }
}
impl EventLogEnvironment {
    pub fn timestamp(&self) -> crate::Timestamp {
        crate::Timestamp::from_native_microsecond_bits(ffi::environment_timestamp(&self.0))
    }
    pub fn field_trials(&self) -> crate::FieldTrials {
        crate::FieldTrials::from_native(ffi::environment_field_trials(&self.0))
    }
}

pub trait RtcEventLogger: Send + Sync + 'static {
    fn log(&self, event: RtcEvent<'_>);
}

/// Factory called on the native worker sequence for each new peer. Concurrent
/// factories/peers may invoke it concurrently; registration and logger ownership
/// are independent of the Rust builder's lifetime. Native creation requires a
/// non-null result. A factory panic is contained and supplies a rejecting
/// native adapter, never a stock replacement. An owned environment view may
/// be retained; construction must not reenter the actor or require owner work.
pub trait RtcEventLogFactory: Send + Sync + 'static {
    fn create(&self, environment: EventLogEnvironment) -> Box<dyn RtcEventLogger>;
}

impl<T: RtcEventLogger + ?Sized> RtcEventLogger for Arc<T> {
    fn log(&self, event: RtcEvent<'_>) {
        (**self).log(event);
    }
}
impl<T: RtcEventLogFactory + ?Sized> RtcEventLogFactory for Arc<T> {
    fn create(&self, environment: EventLogEnvironment) -> Box<dyn RtcEventLogger> {
        (**self).create(environment)
    }
}

pub(crate) struct RustRtcEventLogFactory(pub Option<Arc<dyn RtcEventLogFactory>>);
impl Drop for RustRtcEventLogFactory {
    fn drop(&mut self) {
        let provider = self.0.take();
        let _ = catch_provider(|| drop(provider));
    }
}
pub(crate) struct RustRtcEventLog {
    logger: Option<Box<dyn RtcEventLogger>>,
    failed: AtomicBool,
    // Destroy the provider before releasing its creation dependencies.
    _environment: Option<EventLogEnvironment>,
}
impl RustRtcEventLog {
    pub(crate) fn from_logger(logger: Option<Box<dyn RtcEventLogger>>) -> Box<Self> {
        Box::new(Self {
            logger,
            failed: AtomicBool::new(false),
            _environment: None,
        })
    }
}
impl Drop for RustRtcEventLog {
    fn drop(&mut self) {
        let logger = self.logger.take();
        let _ = catch_provider(|| drop(logger));
    }
}
pub(crate) fn rust_event_log_create(
    factory: &RustRtcEventLogFactory,
    environment: cxx::UniquePtr<ffi::NativeEnvironment>,
) -> Box<RustRtcEventLog> {
    let environment = EventLogEnvironment(environment);
    let logger = catch_provider(|| {
        factory
            .0
            .as_ref()
            .map(|factory| factory.create(environment.clone()))
    })
    .ok()
    .flatten();
    let failed = logger.is_none();
    Box::new(RustRtcEventLog {
        logger,
        failed: AtomicBool::new(failed),
        _environment: Some(environment),
    })
}
pub(crate) fn rust_event_log_present(logger: &RustRtcEventLog) -> bool {
    logger.logger.is_some()
}
pub(crate) fn rust_event_log_log(logger: &RustRtcEventLog, event: &ffi::NativeRtcEvent) {
    if logger.failed.load(Ordering::Acquire) {
        return;
    }
    if catch_provider(|| {
        if let Some(logger) = &logger.logger {
            logger.log(RtcEvent { native: event });
        }
    })
    .is_err()
    {
        logger.failed.store(true, Ordering::Release);
    }
}
