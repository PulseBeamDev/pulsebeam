use std::{net::SocketAddr, time::Instant};

use is::{Candidate, IceCreds};
use str0m::crypto::{Fingerprint, dtls::DtlsCert};

use crate::{
    AcceptError, ConnectionConfig, ConnectionEntropy, ConnectionLimits, LocalCandidate,
    LocalIceCredentials, RtcConnection, RtpCapabilities,
    connection::EntropyConsumer,
    negotiation,
    transport::{self, DtlsRole, TransportConfig},
};

/// The transport facts carried in authenticated signaling, not a media grant.
#[derive(Clone, Debug)]
pub struct UdpRtpParameters {
    pub ice: LocalIceCredentials,
    pub candidates: Vec<SocketAddr>,
    pub fingerprint: [u8; 32],
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UdpRtpRole {
    /// Full controlling ICE, active DTLS.
    Client,
    /// Controlled ICE-Lite, passive DTLS.
    Edge,
}

/// One ICE/DTLS attempt. Exchange its transport facts over authenticated
/// signaling, then consume it to start typed RTP without SDP or SCTP.
pub struct UdpRtpBootstrap {
    parameters: UdpRtpParameters,
    local_candidates: Box<[Candidate]>,
    certificate: DtlsCert,
    entropy: EntropyConsumer,
    limits: ConnectionLimits,
}

impl UdpRtpBootstrap {
    pub fn prepare(
        candidates: Vec<SocketAddr>,
        credentials: Option<LocalIceCredentials>,
        limits: ConnectionLimits,
        entropy: ConnectionEntropy,
    ) -> Result<Self, AcceptError> {
        let limits = limits.validate()?;
        let local_candidates = udp_candidates(&candidates)?;
        let mut entropy = EntropyConsumer::new(entropy);
        let (certificate, fingerprint) = negotiation::dtls_identity(&mut entropy)?;
        let ice = negotiation::local_ice(credentials.as_ref(), &mut entropy);
        let parameters = UdpRtpParameters {
            ice: LocalIceCredentials::new(ice.ufrag, ice.password)?,
            candidates,
            fingerprint: fingerprint
                .value
                .as_ref()
                .try_into()
                .map_err(|_| AcceptError::CryptographicFailure)?,
        };
        Ok(Self {
            parameters,
            local_candidates,
            certificate,
            entropy,
            limits,
        })
    }

    pub const fn parameters(&self) -> &UdpRtpParameters {
        &self.parameters
    }

    pub fn connect(
        mut self,
        peer: UdpRtpParameters,
        role: UdpRtpRole,
        capabilities: RtpCapabilities,
        at: Instant,
    ) -> Result<RtcConnection, AcceptError> {
        let remote_candidates = udp_candidates(&peer.candidates)?;
        let controlling = role == UdpRtpRole::Client;
        let config = TransportConfig::from_candidates(
            ice_credentials(&self.parameters.ice),
            self.local_candidates,
            ice_credentials(&peer.ice),
            remote_candidates,
            self.certificate,
            Fingerprint {
                hash_func: "sha-256".to_owned(),
                bytes: peer.fingerprint.to_vec(),
            },
            if controlling {
                DtlsRole::Active
            } else {
                DtlsRole::Passive
            },
        )
        .with_ice_role(
            controlling,
            u64::from_be_bytes(self.entropy.take(b"ice tie breaker")).max(1),
        )
        .with_rtp_payload_types(Box::new([]), Box::new([]));
        let transport = transport::start(config, self.limits, at)
            .map_err(|_| AcceptError::CryptographicFailure)?;
        RtcConnection::start_rtp(transport, self.limits, capabilities, at, &mut self.entropy)
    }
}

fn udp_candidates(addresses: &[SocketAddr]) -> Result<Box<[Candidate]>, AcceptError> {
    if addresses.is_empty() {
        return Err(AcceptError::InvalidConfiguration);
    }
    if addresses.len() > crate::session::MAX_LOCAL_CANDIDATES {
        return Err(AcceptError::SessionLimitExceeded);
    }
    let config = ConnectionConfig {
        local_candidates: addresses.iter().copied().map(LocalCandidate::Udp).collect(),
        ..ConnectionConfig::default()
    }
    .validate()?;
    Ok(negotiation::local_candidates(&config)?.into_boxed_slice())
}

fn ice_credentials(ice: &LocalIceCredentials) -> IceCreds {
    IceCreds {
        ufrag: ice.ufrag().to_owned(),
        pass: ice.password().to_owned(),
    }
}
