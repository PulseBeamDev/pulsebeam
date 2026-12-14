//! Caller-driven Lite establishment and protected RTP.
//!
//! Prepare a [`ClientAttempt`] per generation. Send its UDP facts and offered
//! capabilities via [`LiteEvent::Prepared`] to the shared [`Agent`] lifecycle.
//! The caller owns authenticated HTTPS, sockets, entropy, and scheduling.

use std::{net::SocketAddr, num::NonZeroU64, time::Instant};

pub use pulsebeam_agent_core::{
    Agent, AgentCommand, AgentConfig, AgentError, ConnectionId, ConnectionState, DataDelivery,
    DesiredState, Effect, Generation, HostEvent, HttpEffect, HttpEvent, HttpMethod, HttpRequest,
    HttpResponse, LiteEffect, LiteEvent, LiteResource, OpaquePublication, OpaqueSubscription,
    ResourceCommand, ResourceResult, TimerEffect, TimerEvent, TrackOwner, TrackSelector, TrackSpec,
    assembly, jitter, media, message, resource_control,
};
pub use pulsebeam_core::h264;
pub use pulsebeam_proto::native_lite;
pub use pulsebeam_rtc::{ConnectionEntropy, ConnectionLimits};

use native_lite::{
    AssociationRole, Bootstrap, ControlBinding, DirectionalCapabilities, InvalidAssociationFacts,
    InvalidBootstrap, InvalidProfile, UdpAssociation,
};
use pulsebeam_rtc::{
    AcceptError, LocalIceCredentials, PacketFeedbackKind, RtcConnection, RtpCapabilities,
    UdpRtpBootstrap, UdpRtpControl, UdpRtpControlStream, UdpRtpParameters, UdpRtpRole,
};

pub mod bindings;
mod profiles;
pub mod pump;
pub mod udp;
pub use profiles::NegotiatedProfiles;

/// A connection with the same profile table used to admit packets and create slots.
pub struct ClientSession {
    generation: NonZeroU64,
    rtc: RtcConnection,
    control: UdpRtpControlStream,
    pub profiles: NegotiatedProfiles,
    pub resource_generation: NonZeroU64,
}

impl ClientSession {
    /// Whether RTC created an SCTP association, independent of the compiled engine.
    pub fn has_sctp(&self) -> bool {
        self.rtc.data_channel_capacity().is_some()
    }

    /// Host correlation identity, independent of the negotiated control SSRC pair.
    pub fn generation(&self) -> NonZeroU64 {
        self.generation
    }
}

/// A fresh ICE and DTLS identity bound to one generation and capability offer.
pub struct ClientAttempt {
    generation: NonZeroU64,
    offered: DirectionalCapabilities,
    bootstrap: UdpRtpBootstrap,
}

impl ClientAttempt {
    /// Candidates are concrete local UDP addresses available to the caller.
    /// Supply fresh cryptographic entropy for each attempt. Send the returned
    /// association facts in the authenticated HTTPS request.
    pub fn prepare(
        generation: u64,
        offered: DirectionalCapabilities,
        candidates: Vec<SocketAddr>,
        limits: ConnectionLimits,
        entropy: ConnectionEntropy,
    ) -> Result<(Self, UdpAssociation), BootstrapError> {
        let generation = NonZeroU64::new(generation).ok_or(BootstrapError::Generation)?;
        offered.validate()?;
        let bootstrap = UdpRtpBootstrap::prepare(candidates, None, limits, entropy)?;
        let local = bootstrap.parameters();
        let offer = UdpAssociation::new(
            AssociationRole::Client,
            local.ice.ufrag().to_owned(),
            local.ice.password().to_owned(),
            local.fingerprint,
            local.candidates.clone(),
        )?;
        Ok((
            Self {
                generation,
                offered,
                bootstrap,
            },
            offer,
        ))
    }

    pub fn capabilities(&self) -> &DirectionalCapabilities {
        &self.offered
    }

    /// Consume the verified HTTPS answer and install the exact selected envelope.
    /// The caller must bind the answer's identity to the authenticated request.
    pub fn establish(
        self,
        generation: u64,
        answer: Bootstrap,
        at: Instant,
    ) -> Result<ClientSession, BootstrapError> {
        if generation != self.generation.get() {
            return Err(BootstrapError::Generation);
        }
        let generation = self.generation;
        answer.validate()?;
        let resource_generation = answer
            .control
            .resource_generation()
            .ok_or(InvalidBootstrap::Control)?;
        let profiles = NegotiatedProfiles::check(answer.profiles, &self.offered)?;
        let (rtc, control) = self.connect(
            answer.association,
            answer.control,
            profiles.capabilities()?,
            at,
        )?;
        Ok(ClientSession {
            generation,
            rtc,
            control,
            profiles,
            resource_generation,
        })
    }

    /// Consume the attempt and start full controlling ICE and active DTLS-SRTP.
    /// Install control from the HTTPS answer; media slots are allocated later.
    fn connect(
        self,
        answer: UdpAssociation,
        control: ControlBinding,
        capabilities: RtpCapabilities,
        at: Instant,
    ) -> Result<(RtcConnection, UdpRtpControlStream), BootstrapError> {
        if answer.role() != AssociationRole::Edge {
            return Err(BootstrapError::UnexpectedRole);
        }
        if capabilities.feedback != PacketFeedbackKind::Rfc8888 {
            return Err(BootstrapError::UnsupportedFeedback);
        }
        let (ufrag, password, fingerprint, candidates) = answer.into_parameters();
        let peer = UdpRtpParameters {
            ice: LocalIceCredentials::new(ufrag, password)?,
            candidates,
            fingerprint,
        };
        Ok(self.bootstrap.connect_with_control(
            peer,
            UdpRtpRole::Client,
            capabilities,
            UdpRtpControl {
                client: control.client,
                edge: control.edge,
                payload_type: control.payload_type,
                repair_payload_type: control.repair_payload_type,
                mid_extension_id: control.mid_extension_id,
            },
            at,
        )?)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum BootstrapError {
    #[error("wrong Lite attempt generation")]
    Generation,
    #[error(transparent)]
    Rtc(#[from] AcceptError),
    #[error(transparent)]
    Facts(#[from] InvalidAssociationFacts),
    #[error(transparent)]
    Answer(#[from] InvalidBootstrap),
    #[error(transparent)]
    Profiles(#[from] InvalidProfile),
    #[error("Native Lite expects transport facts from a passive ICE-Lite edge")]
    UnexpectedRole,
    #[error("Native Lite requires RFC 8888 congestion feedback")]
    UnsupportedFeedback,
}

#[cfg(test)]
mod tests;
