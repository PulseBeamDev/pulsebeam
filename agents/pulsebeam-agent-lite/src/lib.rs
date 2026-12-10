//! Native Lite's client-side UDP association and ByteRecord RTP adapter.
//!
//! The caller owns authenticated HTTPS, sockets, entropy, and scheduling. Pass
//! the UDP facts to the signaling owner. Use [`bindings::Bindings`] to own
//! the exact media instances of an established session.

use std::{net::SocketAddr, num::NonZeroU64, time::Instant};

use pulsebeam_proto::native_lite::{
    AssociationRole, Bootstrap, ControlBinding, DirectionalCapabilities, InvalidAssociationFacts,
    InvalidBootstrap, InvalidProfile, UdpAssociation,
};
use pulsebeam_rtc::{
    AcceptError, ConnectionEntropy, ConnectionLimits, LocalIceCredentials, PacketFeedbackKind,
    RtcConnection, RtpCapabilities, UdpRtpBootstrap, UdpRtpControl, UdpRtpControlStream,
    UdpRtpParameters, UdpRtpRole,
};

pub mod bindings;
pub mod byte_record;
mod profiles;
pub mod udp;
pub use profiles::NegotiatedProfiles;

/// A connection with the same profile table used to admit packets and create slots.
pub struct ClientSession {
    pub rtc: RtcConnection,
    pub control: UdpRtpControlStream,
    pub profiles: NegotiatedProfiles,
    pub resource_generation: NonZeroU64,
}

/// One client attempt, with fresh ICE credentials and DTLS identity. For a
/// successor, prepare a new attempt rather than reusing these facts.
pub struct ClientAttempt {
    bootstrap: UdpRtpBootstrap,
}

impl ClientAttempt {
    /// Candidates are concrete local UDP addresses available to the caller.
    /// Supply fresh cryptographic entropy for each attempt. Send the returned
    /// association facts in the authenticated HTTPS request.
    pub fn prepare(
        candidates: Vec<SocketAddr>,
        limits: ConnectionLimits,
        entropy: ConnectionEntropy,
    ) -> Result<(Self, UdpAssociation), BootstrapError> {
        let bootstrap = UdpRtpBootstrap::prepare(candidates, None, limits, entropy)?;
        let local = bootstrap.parameters();
        let offer = UdpAssociation::new(
            AssociationRole::Client,
            local.ice.ufrag().to_owned(),
            local.ice.password().to_owned(),
            local.fingerprint,
            local.candidates.clone(),
        )?;
        Ok((Self { bootstrap }, offer))
    }

    /// Consume the verified HTTPS answer and install the exact selected envelope.
    /// The caller must bind the answer's identity to the authenticated request.
    pub fn establish(
        self,
        answer: Bootstrap,
        offered: &DirectionalCapabilities,
        at: Instant,
    ) -> Result<ClientSession, BootstrapError> {
        answer.validate()?;
        let resource_generation = answer
            .control
            .resource_generation()
            .ok_or(InvalidBootstrap::Control)?;
        let profiles = NegotiatedProfiles::check(answer.profiles, offered)?;
        let (rtc, control) = self.connect(
            answer.association,
            answer.control,
            profiles.capabilities()?,
            at,
        )?;
        Ok(ClientSession {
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
