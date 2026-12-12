use alloc::{string::String, vec::Vec};

use crate::{ChannelId, Generation, HttpResponse, OfferResources, OperationId, TimerId};

#[derive(Clone, Debug, PartialEq)]
pub enum HostEvent {
    Rtc(RtcEvent),
    Quic(QuicEvent),
    Lite(crate::LiteEvent),
    Http(HttpEvent),
    Timer(TimerEvent),
    DataChannel(DataChannelEvent),
}

#[derive(Clone, Debug, PartialEq)]
pub enum QuicEvent {
    Accepted {
        generation: Generation,
        connection_id: String,
        participant_id: String,
        room: Option<String>,
        capabilities: Vec<u8>,
        directional_video_dd: bool,
        data_record_dd: bool,
    },
    Control {
        generation: Generation,
        payload: Vec<u8>,
    },
    ControlSent {
        generation: Generation,
        operation: OperationId,
    },
    Data {
        generation: Generation,
        binding: core::num::NonZeroU16,
        payload: Vec<u8>,
    },
    PictureLoss {
        generation: Generation,
        binding: core::num::NonZeroU16,
        media_ssrc: core::num::NonZeroU32,
    },
    DataSent {
        generation: Generation,
        channel: ChannelId,
        operation: OperationId,
        result: Result<(), String>,
    },
    TransportLost {
        generation: Generation,
        failure: crate::Failure,
    },
    AdmissionFailed {
        generation: Generation,
        failure: crate::Failure,
    },
    Closed {
        generation: Generation,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub enum RtcEvent {
    OfferCreated {
        generation: Generation,
        offer: String,
        resources: OfferResources,
    },
    /// The answer is installed. Preparation failure affects media, not control.
    AnswerApplied {
        generation: Generation,
        preparation: Result<crate::client_sdp::Bindings, crate::client_sdp::Error>,
    },
    MediaPrepared {
        generation: Generation,
        operation: OperationId,
        slots: Vec<crate::SlotBinding>,
        outcome: crate::client_sdp::ApplyOutcome,
        preparation: Result<crate::client_sdp::Bindings, crate::client_sdp::Error>,
    },
    MediaObserved {
        generation: Generation,
        bindings: crate::client_sdp::Bindings,
    },

    BootstrapRejected {
        generation: Generation,
        message: String,
    },
    InitializationFailed {
        generation: Generation,
        class: crate::FailureClass,
    },
    Connected {
        generation: Generation,
    },
    Disconnected {
        generation: Generation,
    },
    Failed {
        generation: Generation,
        message: String,
    },
    Closed {
        generation: Generation,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HttpEvent {
    /// Cancellation won the race. No response can follow for this operation.
    Cancelled { operation: OperationId },
    Response {
        operation: OperationId,
        response: HttpResponse,
    },
    Failed {
        operation: OperationId,
        message: String,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TimerEvent {
    Fired { timer: TimerId },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DataChannelEvent {
    Prepared {
        generation: Generation,
        channel: ChannelId,
        preparation: Result<crate::PreparedDataChannel, String>,
    },
    Opened {
        generation: Generation,
        channel: ChannelId,
    },
    Closed {
        generation: Generation,
        channel: ChannelId,
        /// Both reset directions completed on the original healthy association.
        /// The backend settled sends and fenced old-lifetime delivery.
        reset_complete: bool,
    },
    Message {
        generation: Generation,
        channel: ChannelId,
        binary: bool,
        payload: Vec<u8>,
    },
    Sent {
        operation: OperationId,
        generation: Generation,
        channel: ChannelId,
    },
    SendFailed {
        operation: OperationId,
        generation: Generation,
        channel: ChannelId,
        message: String,
    },
}
