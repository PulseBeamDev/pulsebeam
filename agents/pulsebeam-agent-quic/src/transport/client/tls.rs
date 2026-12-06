use boring::{
    error::ErrorStack,
    hash::MessageDigest,
    ssl::{SslContextBuilder, SslMethod},
    x509::X509VerifyError,
};

/// Native QUIC authentication is independent of the HTTP client's TLS policy.
#[derive(Clone)]
pub struct ClientTls([u8; 32]);

impl ClientTls {
    /// The expected SHA-256 hash of the exact server leaf DER, received over
    /// authenticated HTTPS. It is never inferred from a UDP packet.
    pub fn from_leaf_pin(pin: [u8; 32]) -> Self {
        Self(pin)
    }

    pub(super) fn builder(&self) -> Result<SslContextBuilder, ErrorStack> {
        let mut tls = SslContextBuilder::new(SslMethod::tls())?;
        let pin = self.0;
        tls.set_cert_verify_callback(move |store| {
            let matched = store
                .cert()
                .and_then(|cert| cert.digest(MessageDigest::sha256()).ok())
                .is_some_and(|digest| digest.as_ref() == pin);
            store.set_error(if matched {
                Ok(())
            } else {
                Err(X509VerifyError::APPLICATION_VERIFICATION)
            });
            matched
        });
        Ok(tls)
    }
}
