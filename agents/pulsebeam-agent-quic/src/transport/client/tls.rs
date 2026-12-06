use boring::{
    error::ErrorStack,
    hash::MessageDigest,
    ssl::{SslContextBuilder, SslMethod},
    x509::{
        X509, X509VerifyError,
        store::{X509Store, X509StoreBuilder},
        verify::{X509CheckFlags, X509VerifyFlags},
    },
};

/// Native QUIC authentication is independent of the HTTP client's TLS policy.
#[derive(Clone)]
pub struct ClientTls(Verification);

#[derive(Clone)]
enum Verification {
    Roots(X509Store),
    Leaf([u8; 32]),
}

impl ClientTls {
    pub fn from_der(roots: impl IntoIterator<Item = impl AsRef<[u8]>>) -> Result<Self, ErrorStack> {
        let mut store = X509StoreBuilder::new()?;
        // An explicitly installed trust anchor need not be self-signed.
        store.try_set_flags(X509VerifyFlags::PARTIAL_CHAIN)?;
        for root in roots {
            store.add_cert(X509::from_der(root.as_ref())?)?;
        }
        Ok(Self(Verification::Roots(store.build())))
    }

    /// The expected SHA-256 hash of the exact server leaf DER, received over
    /// authenticated HTTPS. It is never inferred from a UDP packet.
    pub fn from_leaf_pin(pin: [u8; 32]) -> Self {
        Self(Verification::Leaf(pin))
    }

    pub(super) fn builder(&self) -> Result<SslContextBuilder, ErrorStack> {
        let mut tls = SslContextBuilder::new(SslMethod::tls())?;
        match &self.0 {
            Verification::Roots(roots) => {
                tls.set_cert_store_ref(roots);
                tls.set_cert_verify_callback(|store| {
                    store.verify_param_mut().set_hostflags(
                        X509CheckFlags::NEVER_CHECK_SUBJECT | X509CheckFlags::NO_PARTIAL_WILDCARDS,
                    );
                    store.verify_cert().unwrap_or(false)
                });
            }
            Verification::Leaf(pin) => {
                let pin = *pin;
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
            }
        }
        Ok(tls)
    }
}
