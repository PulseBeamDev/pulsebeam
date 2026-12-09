//! Native Lite's client-side UDP association bootstrap.
//!
//! The caller owns authenticated HTTPS, sockets, entropy, and scheduling. Pass
//! the UDP facts to the signaling owner and use the returned RTC connection
//! directly for typed binding installation and packet I/O.

use std::{net::SocketAddr, time::Instant};

use pulsebeam_proto::native_lite::{AssociationRole, InvalidAssociationFacts, UdpAssociation};
use pulsebeam_rtc::{
    AcceptError, ConnectionEntropy, ConnectionLimits, LocalIceCredentials, PacketFeedbackKind,
    RtcConnection, RtpCapabilities, UdpRtpBootstrap, UdpRtpParameters, UdpRtpRole,
};

/// One client attempt, with fresh ICE credentials and DTLS identity. For a
/// successor, prepare a new attempt rather than reusing these facts.
pub struct ClientAttempt {
    bootstrap: UdpRtpBootstrap,
    offer: UdpAssociation,
}

impl ClientAttempt {
    /// Candidates are concrete local UDP addresses available to the caller.
    /// Supply fresh cryptographic entropy for each attempt.
    pub fn prepare(
        candidates: Vec<SocketAddr>,
        limits: ConnectionLimits,
        entropy: ConnectionEntropy,
    ) -> Result<Self, BootstrapError> {
        let bootstrap = UdpRtpBootstrap::prepare(candidates, None, limits, entropy)?;
        let local = bootstrap.parameters();
        let offer = UdpAssociation::new(
            AssociationRole::Client,
            local.ice.ufrag().to_owned(),
            local.ice.password().to_owned(),
            local.fingerprint,
            local.candidates.clone(),
        )?;
        Ok(Self { bootstrap, offer })
    }

    /// The client transport facts to send in authenticated HTTPS signaling.
    pub const fn offer(&self) -> &UdpAssociation {
        &self.offer
    }

    /// Consume the attempt and start full controlling ICE and active DTLS-SRTP.
    /// Capabilities come from the caller's agreed RTP configuration, not from
    /// the transport facts. This creates no media or control binding.
    pub fn connect(
        self,
        answer: UdpAssociation,
        capabilities: RtpCapabilities,
        at: Instant,
    ) -> Result<RtcConnection, BootstrapError> {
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
        Ok(self
            .bootstrap
            .connect(peer, UdpRtpRole::Client, capabilities, at)?)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum BootstrapError {
    #[error(transparent)]
    Rtc(#[from] AcceptError),
    #[error(transparent)]
    Facts(#[from] InvalidAssociationFacts),
    #[error("Native Lite expects transport facts from a passive ICE-Lite edge")]
    UnexpectedRole,
    #[error("Native Lite requires RFC 8888 congestion feedback")]
    UnsupportedFeedback,
}

#[cfg(test)]
mod tests;
