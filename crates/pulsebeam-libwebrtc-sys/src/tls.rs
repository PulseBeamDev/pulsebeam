use crate::ffi;
use std::{fmt, num::NonZeroUsize};

/// Deeply owned native certificate statistics, including the issuer chain.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TlsCertificateStats {
    pub fingerprint: String,
    pub fingerprint_algorithm: String,
    pub base64_certificate: String,
    pub issuer: Option<Box<TlsCertificateStats>>,
}
impl TlsCertificateStats {
    pub fn copy(&self) -> Self {
        self.clone()
    }
    fn from_native(values: Vec<ffi::FfiTlsCertificateStats>) -> Option<Self> {
        let mut issuer = None;
        for value in values.into_iter().rev() {
            issuer = Some(Box::new(Self {
                fingerprint: value.fingerprint,
                fingerprint_algorithm: value.fingerprint_algorithm,
                base64_certificate: value.base64_certificate,
                issuer,
            }));
        }
        issuer.map(|value| *value)
    }
}

/// Owning immutable certificate, independent of a verifier callback's lifetime.
/// Native Clone retains the same immutable certificate bytes, not an identity
/// or mutable SSL session. This leaf is Send + Sync only for the compile-time
/// qualified pinned BoringSSL backend; no backend mutation is exported.
pub struct TlsCertificate {
    native: cxx::UniquePtr<ffi::NativeTlsCertificate>,
}
// SAFETY: native constructors and SDK verifier inputs produce BoringSSLCertificate
// owners. Clone retains immutable, concurrently reference-counted CRYPTO_BUFFER
// bytes. Every exposed operation reads those bytes or creates a new owner. The
// adapter rejects other backends at compile time; raw pointers are not exported.
unsafe impl Send for TlsCertificate {}
unsafe impl Sync for TlsCertificate {}
impl Clone for TlsCertificate {
    fn clone(&self) -> Self {
        Self::from_native(ffi::tls_certificate_clone(self.native()))
            .expect("native certificate clone")
    }
}
impl fmt::Debug for TlsCertificate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TlsCertificate")
            .field("pem", &self.to_pem_string())
            .finish()
    }
}
impl TlsCertificate {
    pub fn from_pem(pem: &str) -> Option<Self> {
        Self::from_native(ffi::tls_certificate_from_pem(pem))
    }
    pub fn to_pem_string(&self) -> String {
        ffi::tls_certificate_pem(self.native())
    }
    pub fn to_der(&self) -> Vec<u8> {
        ffi::tls_certificate_der(self.native())
    }
    pub fn signature_digest_algorithm(&self) -> Option<String> {
        let mut valid = false;
        let value = ffi::tls_certificate_signature_digest(self.native(), &mut valid);
        valid.then_some(value)
    }
    /// Preserves native failure for unsupported algorithms and insufficient
    /// capacity. Zero capacity is a native DCHECK violation and is unrepresentable.
    pub fn compute_digest(&self, algorithm: &str, capacity: NonZeroUsize) -> Option<Vec<u8>> {
        let mut valid = false;
        let value =
            ffi::tls_certificate_digest(self.native(), algorithm, capacity.get(), &mut valid);
        valid.then_some(value)
    }
    pub fn digest(&self, algorithm: &str) -> Option<Vec<u8>> {
        self.compute_digest(
            algorithm,
            NonZeroUsize::new(64).expect("maximum native digest capacity"),
        )
    }
    /// Native Unix seconds, including exactly -1 for unavailable expiration.
    pub fn certificate_expiration_time(&self) -> i64 {
        ffi::tls_certificate_expiration(self.native())
    }
    pub fn stats(&self) -> Option<TlsCertificateStats> {
        TlsCertificateStats::from_native(ffi::tls_certificate_stats(self.native()))
    }
    pub(crate) fn native(&self) -> &ffi::NativeTlsCertificate {
        self.native.as_ref().expect("owned certificate")
    }
    fn from_native(native: cxx::UniquePtr<ffi::NativeTlsCertificate>) -> Option<Self> {
        (!native.is_null()).then_some(Self { native })
    }
}

/// Owns a native leaf-first chain. Empty chains are supported; out-of-range
/// access returns None before entering native's unchecked Get accessor.
pub struct TlsCertificateChain {
    native: cxx::UniquePtr<ffi::NativeTlsCertificateChain>,
}
// SAFETY: immutable owning chain of the qualified certificate leaves described
// above. Appends occur only during exclusive construction, never after publication.
unsafe impl Send for TlsCertificateChain {}
unsafe impl Sync for TlsCertificateChain {}
impl Clone for TlsCertificateChain {
    fn clone(&self) -> Self {
        Self {
            native: ffi::tls_chain_clone(self.native()),
        }
    }
}
impl Default for TlsCertificateChain {
    fn default() -> Self {
        Self::new(Vec::new())
    }
}
impl fmt::Debug for TlsCertificateChain {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TlsCertificateChain")
            .field("len", &self.len())
            .finish()
    }
}
impl TlsCertificateChain {
    pub fn new(certificates: Vec<TlsCertificate>) -> Self {
        let mut native = ffi::tls_chain_new();
        for certificate in certificates {
            ffi::tls_chain_append(native.pin_mut(), certificate.native);
        }
        Self { native }
    }
    pub fn from_certificate(certificate: TlsCertificate) -> Self {
        Self::new(vec![certificate])
    }
    pub fn len(&self) -> usize {
        ffi::tls_chain_size(self.native())
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    pub fn get(&self, index: usize) -> Option<TlsCertificate> {
        TlsCertificate::from_native(ffi::tls_chain_get(self.native(), index))
    }
    pub fn stats(&self) -> Option<TlsCertificateStats> {
        TlsCertificateStats::from_native(ffi::tls_chain_stats(self.native()))
    }
    pub(crate) fn native(&self) -> &ffi::NativeTlsCertificateChain {
        self.native.as_ref().expect("owned certificate chain")
    }
    pub(crate) fn into_native(self) -> cxx::UniquePtr<ffi::NativeTlsCertificateChain> {
        self.native
    }
    pub(crate) fn from_native(
        native: cxx::UniquePtr<ffi::NativeTlsCertificateChain>,
    ) -> Option<Self> {
        (!native.is_null()).then_some(Self { native })
    }
}
