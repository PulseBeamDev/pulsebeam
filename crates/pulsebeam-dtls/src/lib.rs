//! Caller-driven, mutually pinned DTLS-SRTP for RTC endpoints and managed peers.
//!
//! Feed only the selected peer path. Drain [`Association::poll_output`] through
//! [`Output::Timeout`] after each operation. Certificate pins must come from
//! authenticated provisioning.
#![forbid(unsafe_code)]

use std::{fmt, time::Instant};

use aws_lc_rs::digest::{SHA256, digest};
use dimpl::{Config, Dtls, DtlsCertificate};

mod association_output;
use association_output::{
    AssociationOutput, Delivery, Effect, EngineResult, ExportPolicy, Rejection,
};

pub use dimpl::{KeyingMaterial, ProtocolVersion, SrtpProfile};

/// Version policy for the explicitly selected DTLS-SRTP profile.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum SrtpVersion {
    #[default]
    Auto,
    Dtls12,
    Dtls13,
}

#[derive(Clone, Copy)]
enum Profile {
    DtlsSrtp(SrtpVersion),
    FabricWan,
}

impl Profile {
    fn export_policy(self) -> ExportPolicy<SrtpProfile> {
        match self {
            Self::DtlsSrtp(_) => ExportPolicy::Negotiated,
            Self::FabricWan => ExportPolicy::Exact(SrtpProfile::AEAD_AES_256_GCM),
        }
    }
}

/// Public SHA-256 fingerprint of the entire DER leaf certificate.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Fingerprint([u8; 32]);

impl Fingerprint {
    pub const fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    pub const fn to_bytes(self) -> [u8; 32] {
        self.0
    }

    fn of_certificate(certificate: &[u8]) -> Self {
        let mut bytes = [0; 32];
        bytes.copy_from_slice(digest(&SHA256, certificate).as_ref());
        Self(bytes)
    }
}

/// Local certificate and private signing key. There is no private-key accessor.
///
/// Reuse this identity across associations to keep its provisioned pin stable.
/// Each association has independent handshake and traffic-key state.
#[derive(Clone)]
pub struct LocalIdentity(DtlsCertificate);

impl LocalIdentity {
    /// Generate an ECDSA P-256 identity using dimpl's AWS-LC-backed generator.
    pub fn generate() -> Result<Self, Error> {
        Ok(Self(dimpl::certificate::generate_self_signed_certificate()?))
    }

    /// Import a caller-owned P-256 identity in DER certificate/PKCS#8 form.
    /// The caller supplies a matching certificate and fresh private key.
    pub fn from_der(certificate: Vec<u8>, private_key: Vec<u8>) -> Result<Self, Error> {
        if certificate.is_empty()
            || aws_lc_rs::signature::EcdsaKeyPair::from_pkcs8(
                &aws_lc_rs::signature::ECDSA_P256_SHA256_ASN1_SIGNING,
                &private_key,
            )
            .is_err()
        {
            return Err(Error::InvalidIdentity);
        }
        Ok(Self(DtlsCertificate {
            certificate,
            private_key,
        }))
    }

    pub fn certificate_der(&self) -> &[u8] {
        &self.0.certificate
    }

    pub fn fingerprint(&self) -> Fingerprint {
        Fingerprint::of_certificate(&self.0.certificate)
    }
}

impl fmt::Debug for LocalIdentity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LocalIdentity")
            .field("fingerprint", &self.fingerprint())
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Role {
    Client,
    Server,
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("identity generation failed: {0}")]
    Identity(#[from] dimpl::certificate::CertificateError),
    #[error("invalid local certificate or private key")]
    InvalidIdentity,
    #[error("DTLS failed: {0}")]
    Protocol(#[from] dimpl::Error),
    #[error("peer certificate does not match the provisioned fingerprint")]
    PeerMismatch,
    #[error("application traffic requires a completed, pinned handshake")]
    NotConnected,
    #[error("caller time moved backwards")]
    TimeWentBackwards,
    #[error("unsupported DTLS output event")]
    UnsupportedOutput,
    #[error("the Fabric WAN association did not negotiate AES-256-GCM SRTP")]
    WanSrtpProfile,
    #[error("association is closed")]
    Closed,
}

/// One output per poll. Continue polling until `Timeout` or `Closed`.
pub enum Output<'a> {
    Datagram(&'a [u8]),
    ApplicationData(&'a [u8]),
    /// The handshake and the expected certificate pin have both been verified.
    Connected,
    /// Authenticated DTLS-SRTP exporter output.
    KeyingMaterial(KeyingMaterial, SrtpProfile),
    Timeout(Instant),
    BufferTooSmall {
        needed: usize,
    },
    /// Internal progress, with no application-visible data.
    Progress,
    Closed,
}

impl fmt::Debug for Output<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Datagram(bytes) => f.debug_tuple("Datagram").field(&bytes.len()).finish(),
            Self::ApplicationData(bytes) => f
                .debug_tuple("ApplicationData")
                .field(&bytes.len())
                .finish(),
            Self::Connected => f.write_str("Connected"),
            Self::KeyingMaterial(_, profile) => {
                f.debug_tuple("KeyingMaterial").field(profile).finish()
            }
            Self::Timeout(at) => f.debug_tuple("Timeout").field(at).finish(),
            Self::BufferTooSmall { needed } => f
                .debug_struct("BufferTooSmall")
                .field("needed", needed)
                .finish(),
            Self::Progress => f.write_str("Progress"),
            Self::Closed => f.write_str("Closed"),
        }
    }
}

/// One mutually pinned DTLS-SRTP association.
///
/// A protocol error, pin mismatch or premature inbound application data destroys
/// the engine. Local readiness/time errors do not destroy it. Dropping
/// or closing an association does not guarantee notification of the peer.
pub struct Association {
    inner: Option<Dtls>,
    expected_peer: Fingerprint,
    output: AssociationOutput<KeyingMaterial, SrtpProfile>,
    now: Instant,
}

impl fmt::Debug for Association {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Association")
            .field("connected", &self.is_connected())
            .field("closed", &self.inner.is_none())
            .finish_non_exhaustive()
    }
}

// Use the same OS entropy boundary as ICE. AWS-LC's internal RNG bypasses
// the simulator's process-isolated draws, including for retransmit jitter.
#[derive(Debug)]
struct OsRandom;

impl dimpl::crypto::SecureRandom for OsRandom {
    fn fill(&self, bytes: &mut [u8]) -> Result<(), dimpl::CryptoError> {
        getrandom::fill(bytes)
            .map_err(|_| dimpl::CryptoError::OperationFailed(dimpl::CryptoOperation::FillRandom))
    }
}

fn provider() -> Result<dimpl::crypto::CryptoProvider, dimpl::Error> {
    use dimpl::crypto::{Dtls13CipherSuite as Suite, SupportedDtls13CipherSuite};
    use std::sync::LazyLock;

    // Config filters the provider's list without reordering it.
    static SUITES: LazyLock<Option<[&dyn SupportedDtls13CipherSuite; 3]>> = LazyLock::new(|| {
        let suites = dimpl::crypto::aws_lc_rs::default_provider().dtls13_cipher_suites;
        let find = |id| suites.iter().copied().find(|suite| suite.suite() == id);
        Some([
            find(Suite::AES_256_GCM_SHA384)?,
            find(Suite::AES_128_GCM_SHA256)?,
            find(Suite::CHACHA20_POLY1305_SHA256)?,
        ])
    });
    Ok(dimpl::crypto::CryptoProvider {
        secure_random: &OsRandom,
        dtls13_cipher_suites: SUITES
            .as_ref()
            .ok_or(dimpl::ConfigError::NoCipherSuitesAfterFiltering)?,
        ..dimpl::crypto::aws_lc_rs::default_provider()
    })
}

#[allow(
    clippy::disallowed_types,
    reason = "dimpl requires Arc<Config>; this is immutable, cold-path configuration, not shared packet state."
)]
fn config(
    mtu: usize,
    key_limit: Option<u64>,
    profile: Profile,
) -> Result<std::sync::Arc<Config>, dimpl::Error> {
    let mut builder = Config::builder()
        .with_crypto_provider(provider()?)
        .require_client_certificate(true)
        .mtu(mtu)
        .max_queue_rx(32)
        .max_queue_tx(32);
    builder = match profile {
        Profile::FabricWan => builder
            // Allow the first three retries (1 + 2 + 4 seconds, up to 25%
            // jitter), then reopen instead of spending the entire ownership
            // lease waiting for a fourth flight to a retired association.
            .handshake_timeout(std::time::Duration::from_secs(9))
            .dtls12_cipher_suites(&[])
            .srtp_profiles(&[SrtpProfile::AEAD_AES_256_GCM]),
        Profile::DtlsSrtp(_) => builder.use_server_cookie(false).srtp_profiles(&[
            SrtpProfile::AEAD_AES_256_GCM,
            SrtpProfile::AEAD_AES_128_GCM,
            SrtpProfile::AES128_CM_SHA1_80,
        ]),
    };
    if let Some(limit) = key_limit {
        builder = builder.aead_encryption_limit(limit);
    }
    Ok(std::sync::Arc::new(builder.build()?))
}

impl Association {
    /// WebRTC-compatible DTLS-SRTP with a purpose-specific authenticated exporter.
    pub fn dtls_srtp(
        role: Role,
        local: &LocalIdentity,
        expected_peer: Fingerprint,
        mtu: usize,
        now: Instant,
        version: SrtpVersion,
    ) -> Result<Self, Error> {
        Self::with_profile(
            role,
            local,
            expected_peer,
            mtu,
            now,
            None,
            Profile::DtlsSrtp(version),
        )
    }

    /// Require DTLS 1.3 and the managed peer SRTP exporter profile.
    pub fn fabric_wan(
        role: Role,
        local: &LocalIdentity,
        expected_peer: Fingerprint,
        bootstrap_mtu: usize,
        now: Instant,
    ) -> Result<Self, Error> {
        Self::with_profile(
            role,
            local,
            expected_peer,
            bootstrap_mtu,
            now,
            None,
            Profile::FabricWan,
        )
    }

    fn with_profile(
        role: Role,
        local: &LocalIdentity,
        expected_peer: Fingerprint,
        mtu: usize,
        now: Instant,
        key_limit: Option<u64>,
        profile: Profile,
    ) -> Result<Self, Error> {
        // Only static certificate credentials are copied, never live traffic state.
        let config = config(mtu, key_limit, profile)?;
        let mut inner = match profile {
            Profile::FabricWan | Profile::DtlsSrtp(SrtpVersion::Dtls13) => {
                Dtls::new_13(config, local.0.clone(), now)
            }
            Profile::DtlsSrtp(SrtpVersion::Dtls12) => Dtls::new_12(config, local.0.clone(), now),
            Profile::DtlsSrtp(SrtpVersion::Auto) => Dtls::new_auto(config, local.0.clone(), now),
        };
        inner.set_active(role == Role::Client);
        Ok(Self {
            inner: Some(inner),
            expected_peer,
            output: AssociationOutput::new(profile.export_policy()),
            now,
        })
    }

    pub fn is_connected(&self) -> bool {
        self.output.is_connected()
    }

    pub fn protocol_version(&self) -> Option<ProtocolVersion> {
        self.inner.as_ref().and_then(Dtls::protocol_version)
    }

    pub fn negotiated_srtp_profile(&self) -> Option<SrtpProfile> {
        self.output.negotiated_srtp_profile()
    }

    /// Queue a graceful close-notify, then drain output. `close` remains immediate.
    pub fn shutdown(&mut self) -> Result<(), Error> {
        let result = self.inner.as_mut().ok_or(Error::Closed)?.close();
        self.protocol_result(result)
    }

    /// Feed a UDP payload from the selected peer after advancing time and draining.
    pub fn handle_packet(&mut self, datagram: &[u8]) -> Result<(), Error> {
        let result = self
            .inner
            .as_mut()
            .ok_or(Error::Closed)?
            .handle_packet(datagram);
        self.protocol_result(result)
    }

    /// Advance virtual or real caller time, without reading a clock internally.
    pub fn handle_timeout(&mut self, now: Instant) -> Result<(), Error> {
        if now < self.now {
            return Err(Error::TimeWentBackwards);
        }
        let result = self
            .inner
            .as_mut()
            .ok_or(Error::Closed)?
            .handle_timeout(now);
        self.now = now;
        self.protocol_result(result)
    }

    /// Queue a WebRTC application record after pin and exporter verification.
    pub fn send_application_data(&mut self, data: &[u8]) -> Result<(), Error> {
        if self.inner.is_none() {
            return Err(Error::Closed);
        }
        if !self.is_connected() {
            return Err(Error::NotConnected);
        }
        let result = self
            .inner
            .as_mut()
            .ok_or(Error::Closed)?
            .send_application_data(data)
            .map(|_| ());
        self.protocol_result(result)
    }

    pub fn poll_output<'a>(&mut self, buffer: &'a mut [u8]) -> Result<Output<'a>, Error> {
        let Some(inner) = self.inner.as_mut() else {
            return Ok(Output::Closed);
        };
        let effect = self.output.poll(|| {
            Ok(match inner.poll_output(buffer) {
                dimpl::Output::Packet(bytes) => EngineResult::Deliver(Delivery::Datagram(bytes)),
                dimpl::Output::ApplicationData(bytes) => {
                    EngineResult::Deliver(Delivery::Application(bytes))
                }
                dimpl::Output::Timeout(at) => EngineResult::Deliver(Delivery::Timeout(at)),
                dimpl::Output::BufferTooSmall { needed } => {
                    EngineResult::Deliver(Delivery::BufferTooSmall { needed })
                }
                dimpl::Output::PeerCert(der) => EngineResult::PeerPin {
                    matched: Fingerprint::of_certificate(der) == self.expected_peer,
                },
                dimpl::Output::Connected => EngineResult::HandshakeComplete,
                dimpl::Output::KeyingMaterial(material, profile) => {
                    EngineResult::SrtpExport(material, profile)
                }
                dimpl::Output::CloseNotify => EngineResult::CloseNotify,
                _ => return Err(Rejection::UnsupportedOutput),
            })
        });
        Ok(match effect {
            Ok(Effect::Deliver(Delivery::Datagram(bytes))) => Output::Datagram(bytes),
            Ok(Effect::Deliver(Delivery::Application(bytes))) => Output::ApplicationData(bytes),
            Ok(Effect::Deliver(Delivery::Timeout(at))) => Output::Timeout(at),
            Ok(Effect::Deliver(Delivery::BufferTooSmall { needed })) => {
                Output::BufferTooSmall { needed }
            }
            Ok(Effect::Connected) => Output::Connected,
            Ok(Effect::Export(material, profile)) => Output::KeyingMaterial(material, profile),
            Ok(Effect::Progress) => Output::Progress,
            Ok(Effect::Closed) => {
                self.close();
                Output::Closed
            }
            Err(rejection) => {
                self.close();
                return Err(match rejection {
                    Rejection::PeerMismatch => Error::PeerMismatch,
                    Rejection::NotConnected => Error::NotConnected,
                    Rejection::WrongSrtpProfile => Error::WanSrtpProfile,
                    Rejection::UnsupportedOutput => Error::UnsupportedOutput,
                });
            }
        })
    }

    /// Immediately discard local association state, without a peer-close guarantee.
    pub fn close(&mut self) {
        self.inner = None;
        self.output.close();
    }

    fn protocol_result(&mut self, result: Result<(), dimpl::Error>) -> Result<(), Error> {
        result.map_err(|error| {
            self.close();
            Error::Protocol(error)
        })
    }
}

#[cfg(test)]
mod tests;
