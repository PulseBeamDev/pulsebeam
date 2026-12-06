use std::{io, path::Path};

use boring::{
    error::ErrorStack,
    pkey::{PKey, Private},
    ssl::{SslContextBuilder, SslMethod, SslVerifyMode},
    x509::X509,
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
