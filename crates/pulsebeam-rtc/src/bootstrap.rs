mod control;

pub use control::UdpRtpControlStream;

use std::{net::SocketAddr, time::Instant};

use is::{Candidate, IceCreds};
use str0m::crypto::{Fingerprint, dtls::DtlsCert};

use crate::{
    AcceptError, ConnectionConfig, ConnectionEntropy, ConnectionLimits, LocalCandidate,
    LocalIceCredentials, MediaKind, PacketFeedbackKind, RtcConnection, RtcpParameters, RtpBinding,
    RtpCapabilities, RtpCodec, RtpCodecCapability, RtpCodecParameters, RtpConfigurationPatch,
    RtpEncoding, RtpExtensionMapping,
    connection::EntropyConsumer,
    negotiation,
    rtp_config::{CONTROL_CODEC, MID_EXTENSION},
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

pub const CONTROL_MID: &str = "control";
const CONTROL_CLOCK_RATE: u32 = 90_000;

/// The agreed bidirectional control binding. Both ends install the same facts
/// with opposite directions. Each pair is primary SSRC followed by RTX SSRC.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct UdpRtpControl {
    pub client: [u32; 2],
    pub edge: [u32; 2],
    pub payload_type: u8,
    pub repair_payload_type: u8,
    pub mid_extension_id: u8,
}

impl UdpRtpControl {
    fn receive_and_send(self, role: UdpRtpRole) -> ([u32; 2], [u32; 2]) {
        match role {
            UdpRtpRole::Client => (self.edge, self.client),
            UdpRtpRole::Edge => (self.client, self.edge),
        }
    }

    fn binding(self, [primary, repair]: [u32; 2], parameters: RtpCodecParameters) -> RtpBinding {
        RtpBinding {
            mid: CONTROL_MID.to_owned(),
            kind: MediaKind::Control,
            extmap_allow_mixed: None,
            codec: RtpCodec {
                payload_type: self.payload_type,
                parameters,
                repair_payload_type: Some(self.repair_payload_type),
            },
            rtcp: RtcpParameters {
                cname: format!("control-{primary}"),
                reduced_size: false,
            },
            extensions: vec![RtpExtensionMapping {
                id: self.mid_extension_id,
                uri: MID_EXTENSION.to_owned(),
            }],
            encodings: vec![RtpEncoding {
                primary,
                repair: Some(repair),
                rid: None,
                active: true,
            }],
        }
    }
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

    /// Start typed RTP and return its already installed control stream.
    pub fn connect_with_control(
        mut self,
        peer: UdpRtpParameters,
        role: UdpRtpRole,
        mut capabilities: RtpCapabilities,
        control: UdpRtpControl,
        at: Instant,
    ) -> Result<(RtcConnection, UdpRtpControlStream), AcceptError> {
        if capabilities.feedback != PacketFeedbackKind::Rfc8888
            || !(96..=127).contains(&control.payload_type)
            || !(96..=127).contains(&control.repair_payload_type)
            || control.payload_type == control.repair_payload_type
            || control.mid_extension_id == 0
        {
            return Err(AcceptError::InvalidConfiguration);
        }
        let [client_primary, client_repair] = control.client;
        let [edge_primary, edge_repair] = control.edge;
        let mut ssrcs = [client_primary, client_repair, edge_primary, edge_repair];
        ssrcs.sort_unstable();
        if ssrcs.first() == Some(&0)
            || ssrcs
                .windows(2)
                .any(|pair| matches!(pair, [a, b] if a == b))
        {
            return Err(AcceptError::InvalidConfiguration);
        }
        let parameters = RtpCodecParameters {
            name: Some(CONTROL_CODEC.to_owned()),
            clock_rate: CONTROL_CLOCK_RATE,
            channels: None,
            fmtp: Default::default(),
            feedback: ["ack ccfb".to_owned(), "nack".to_owned()].into(),
        };
        capabilities.codecs.push(RtpCodecCapability {
            parameters: parameters.clone(),
            repair: true,
        });
        capabilities.extensions.insert(MID_EXTENSION.to_owned());
        let (rx, tx) = control.receive_and_send(role);
        let stream = UdpRtpControlStream::new(
            control,
            role,
            at,
            self.entropy.take(b"udp rtp control clock"),
        );
        let mut connection = self.connect(peer, role, capabilities, at)?;
        connection
            .update_rtp(RtpConfigurationPatch {
                inbound: vec![control.binding(rx, parameters.clone())],
                outbound: vec![control.binding(tx, parameters)],
                ..Default::default()
            })
            .map_err(|_| AcceptError::InvalidConfiguration)?;
        Ok((connection, stream))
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
