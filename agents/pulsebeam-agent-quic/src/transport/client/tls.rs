use boring::{
    error::ErrorStack,
    ssl::{SslContextBuilder, SslMethod},
    x509::{
        X509,
        store::{X509Store, X509StoreBuilder},
        verify::{X509CheckFlags, X509VerifyFlags},
    },
};

/// Explicit native QUIC trust anchors. The HTTP client has its own independent
/// trust configuration. No system default roots are loaded here.
#[derive(Clone)]
pub struct ClientTls(X509Store);

impl ClientTls {
    pub fn from_der(roots: impl IntoIterator<Item = impl AsRef<[u8]>>) -> Result<Self, ErrorStack> {
        let mut store = X509StoreBuilder::new()?;
        // An explicitly installed trust anchor need not be self-signed.
        store.try_set_flags(X509VerifyFlags::PARTIAL_CHAIN)?;
        for root in roots {
            store.add_cert(X509::from_der(root.as_ref())?)?;
        }
        Ok(Self(store.build()))
    }

    pub(super) fn builder(&self) -> Result<SslContextBuilder, ErrorStack> {
        let mut tls = SslContextBuilder::new(SslMethod::tls())?;
        tls.set_cert_store_ref(&self.0);
        tls.set_cert_verify_callback(|store| {
            let param = store.verify_param_mut();
            // The placement authority authenticates a SAN, not a legacy CN.
            param.set_hostflags(
                X509CheckFlags::NEVER_CHECK_SUBJECT | X509CheckFlags::NO_PARTIAL_WILDCARDS,
            );
            #[cfg(feature = "sim")]
            {
                use std::time::{SystemTime, UNIX_EPOCH};
                // BoringSSL's built-in wall clock does not read the simulator
                // clock. Keep its full chain, validity and hostname checks.
                let Ok(now) = SystemTime::now().duration_since(UNIX_EPOCH) else {
                    return false;
                };
                let Ok(secs) = now.as_secs().try_into() else {
                    return false;
                };
                param.set_time(secs);
            }
            store.verify_cert().unwrap_or(false)
        });
        Ok(tls)
    }
}
