use std::{io, path::Path};

use boring::{
    asn1::Asn1Time,
    bn::{BigNum, MsbOption},
    ec::{EcGroup, EcKey},
    error::ErrorStack,
    hash::MessageDigest,
    nid::Nid,
    pkey::{PKey, Private},
    ssl::{SslContextBuilder, SslMethod, SslVerifyMode},
    x509::{X509, X509Name},
};

use crate::quiche_driver::ServerConfig;

/// Immutable server identity. Each logical QUIC listener constructs its own
/// configuration from this identity; no QUIC connection state is shared.
#[derive(Clone)]
pub struct ServerTls {
    leaf: X509,
    intermediates: Vec<X509>,
    key: PKey<Private>,
}

impl ServerTls {
    /// Create a private identity for this process, shared by its UDP listeners.
    pub fn generate() -> io::Result<Self> {
        Self::self_signed().map_err(invalid_identity)
    }

    fn self_signed() -> Result<Self, ErrorStack> {
        let group = EcGroup::from_curve_name(Nid::X9_62_PRIME256V1)?;
        let key = PKey::from_ec_key(EcKey::generate(&group)?)?;
        let mut name = X509Name::builder()?;
        name.append_entry_by_text("CN", "PulseBeam Native QUIC")?;
        let name = name.build();
        let mut serial = BigNum::new()?;
        serial.rand(128, MsbOption::ONE, false)?;
        let serial = serial.to_asn1_integer()?;
        let not_before = Asn1Time::days_from_now(0)?;
        let not_after = Asn1Time::days_from_now(365)?;
        let mut leaf = X509::builder()?;
        leaf.set_version(2)?;
        leaf.set_serial_number(&serial)?;
        leaf.set_subject_name(&name)?;
        leaf.set_issuer_name(&name)?;
        leaf.set_pubkey(&key)?;
        leaf.set_not_before(&not_before)?;
        leaf.set_not_after(&not_after)?;
        leaf.sign(&key, MessageDigest::sha256())?;
        Ok(Self {
            leaf: leaf.build(),
            intermediates: Vec::new(),
            key,
        })
    }

    pub fn leaf_pin(&self) -> io::Result<[u8; 32]> {
        self.leaf
            .digest(MessageDigest::sha256())
            .map_err(invalid_identity)?
            .as_ref()
            .try_into()
            .map_err(|_| io::Error::other("invalid QUIC leaf digest length"))
    }

    pub fn from_pem(cert_path: &Path, key_path: &Path) -> io::Result<Self> {
        let invalid_chain = |_| io::Error::other("cannot load QUIC certificate chain PEM");
        let certificates =
            X509::stack_from_pem(&std::fs::read(cert_path)?).map_err(invalid_chain)?;
        let key = PKey::private_key_from_pem(&std::fs::read(key_path)?)
            .map_err(|_| io::Error::other("cannot load QUIC private key PEM"))?;
        Self::from_parts(certificates, key)
    }

    pub fn from_der(
        certificates: impl IntoIterator<Item = impl AsRef<[u8]>>,
        key: &[u8],
    ) -> io::Result<Self> {
        let certificates = certificates
            .into_iter()
            .map(|cert| X509::from_der(cert.as_ref()))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| io::Error::other("invalid QUIC certificate DER"))?;
        let key = PKey::private_key_from_der(key)
            .map_err(|_| io::Error::other("invalid QUIC private key DER"))?;
        Self::from_parts(certificates, key)
    }

    fn from_parts(certificates: Vec<X509>, key: PKey<Private>) -> io::Result<Self> {
        let mut chain = certificates.into_iter();
        let leaf = chain
            .next()
            .ok_or_else(|| io::Error::other("QUIC certificate chain is empty"))?;
        let identity = Self {
            leaf,
            intermediates: chain.collect(),
            key,
        };
        identity.builder().map_err(invalid_identity)?;
        Ok(identity)
    }

    fn builder(&self) -> Result<SslContextBuilder, ErrorStack> {
        let mut tls = SslContextBuilder::new(SslMethod::tls())?;
        // TLS authenticates the server. Physical admission authenticates the
        // client using the existing controller-owned application proof.
        tls.set_verify(SslVerifyMode::NONE);
        tls.set_certificate(&self.leaf)?;
        for cert in &self.intermediates {
            tls.add_extra_chain_cert(cert.clone())?;
        }
        tls.set_private_key(&self.key)?;
        tls.check_private_key()?;
        Ok(tls)
    }

    pub fn listener_config(&self) -> io::Result<ServerConfig> {
        ServerConfig::new(self.builder().map_err(invalid_identity)?)
            .map_err(|_| io::Error::other("cannot configure QUIC server TLS"))
    }
}

fn invalid_identity(_: ErrorStack) -> io::Error {
    io::Error::other("invalid QUIC TLS certificate or key")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_identity_pins_the_tls_leaf_before_application_admission() {
        use crate::{
            quiche_driver::{ConnectionDriver, ConnectionId, Error, Output, Submission},
            transport::{
                client::{ClientTls, ClientTransport},
                routing,
            },
        };
        use std::{
            net::SocketAddr,
            time::{Duration, Instant, SystemTime},
        };

        fn transfer<A, B>(
            sender: &mut ConnectionDriver<A>,
            receiver: &mut ConnectionDriver<B>,
            now: Instant,
        ) -> Result<(), Error> {
            sender.prepare_output(now)?;
            if let Output::Ready(packet) = sender.output(now) {
                let (id, from, to, mut bytes) =
                    (packet.id, packet.from, packet.to, packet.payload.to_vec());
                sender.settle_output(id, Submission::Submitted).unwrap();
                match receiver.receive(now, SystemTime::UNIX_EPOCH, &mut bytes, from, to) {
                    Ok(_) | Err(Error::Done) => (),
                    Err(error) => return Err(error),
                }
            }
            Ok(())
        }

        let identity = ServerTls::generate().unwrap();
        let pin = identity.leaf_pin().unwrap();
        assert_eq!(identity.clone().leaf_pin().unwrap(), pin);
        let different_pin = ServerTls::generate().unwrap().leaf_pin().unwrap();
        assert_ne!(pin, different_pin);
        let local = SocketAddr::from(([127, 0, 0, 1], 8000));
        let remote = SocketAddr::from(([127, 0, 0, 1], 4433));
        for (expected, accepted) in [(pin, true), (different_pin, false)] {
            let initial = routing::mint(0).unwrap();
            let mut now = Instant::now();
            let mut server: ConnectionDriver = ConnectionDriver::accept(
                now,
                &mut identity.listener_config().unwrap(),
                &ConnectionId::from_ref(&initial),
                None,
                None,
                remote,
                local,
            )
            .unwrap();
            let mut client: ClientTransport = ClientTransport::connect(
                now,
                &ClientTls::from_leaf_pin(expected),
                local,
                remote,
                "unrelated.example",
                initial,
            )
            .unwrap();
            let mut result = None;
            for _ in 0..128 {
                now += Duration::from_millis(1);
                let client = client.connection();
                transfer(client, &mut server, now).unwrap();
                match transfer(&mut server, client, now) {
                    Err(Error::TlsFail) => {
                        assert!(!client.is_established());
                        result = Some(false);
                    }
                    Err(error) => panic!("unexpected TLS exchange error: {error:?}"),
                    Ok(()) if client.is_established() && server.is_established() => {
                        result = Some(true)
                    }
                    Ok(()) => (),
                }
                if result.is_some() {
                    break;
                }
            }
            assert_eq!(result, Some(accepted));
        }
    }

    #[test]
    fn der_identity_checks_key_and_requires_a_leaf() {
        let name = "edge.example.test".to_owned();
        let matching = rcgen::generate_simple_self_signed([name.clone()]).unwrap();
        let other = rcgen::generate_simple_self_signed([name]).unwrap();
        let leaf = [matching.cert.der()];
        let key = matching.signing_key.serialize_der();
        let identity = ServerTls::from_der(leaf, &key).unwrap();
        assert!(identity.listener_config().is_ok());
        assert!(identity.clone().listener_config().is_ok());
        assert!(ServerTls::from_der(leaf, &other.signing_key.serialize_der()).is_err());
        assert!(ServerTls::from_der(std::iter::empty::<&[u8]>(), &key).is_err());
    }
}
