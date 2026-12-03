pub use pulsebeam_steer::WireIceToken;

#[cfg(test)]
use crate::route::TransportRoute;

pub struct IceCredentials {
    pub ufrag: String,
    pub pass: String,
}

#[cfg(test)]
pub(crate) fn test_credentials() -> IceCredentials {
    IceCredentials {
        ufrag: "server".to_owned(),
        pass: "testonlyicepassword1234567890".to_owned(),
    }
}

// 15 random bytes give 24 Crockford characters, exceeding the ICE minimum of 22.
const PASS_RAW_LEN: usize = 15;
pub const ENCODED_LEN: usize = pulsebeam_steer::ufrag::ENCODED_LEN;

/// The node-scoped ICE identity carried by the fixed-width v0 wire codec.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IceUfrag(pulsebeam_steer::IceUfrag);

impl IceUfrag {
    pub const ENCODED_LEN: usize = ENCODED_LEN;

    pub const fn new(cluster_id: u16, node_id: u16, token: WireIceToken, epoch: u16) -> Self {
        Self(pulsebeam_steer::IceUfrag::new(
            cluster_id, node_id, token, epoch,
        ))
    }

    #[cfg(test)]
    pub(crate) const fn for_legacy_transport(
        cluster_id: u16,
        node_id: u16,
        transport: TransportRoute,
        epoch: u16,
    ) -> Self {
        Self::new(
            cluster_id,
            node_id,
            WireIceToken::from_raw(transport.get()),
            epoch,
        )
    }

    pub const fn cluster_id(self) -> u16 {
        self.0.cluster_id()
    }

    pub const fn node_id(self) -> u16 {
        self.0.node_id()
    }

    pub const fn token(self) -> WireIceToken {
        self.0.token()
    }

    pub const fn epoch(self) -> u16 {
        self.0.epoch()
    }

    pub fn encode(&self) -> String {
        self.0.encode_ascii().into_iter().map(char::from).collect()
    }

    pub fn decode(s: &str) -> Option<Self> {
        pulsebeam_steer::IceUfrag::decode_ascii(s.as_bytes()).map(Self)
    }

    /// Build routing credentials with a fresh authentication secret.
    pub fn into_ice_creds(self) -> IceCredentials {
        // The ICE password is the only thing authenticating a peer against this
        // route, so it comes from OS entropy directly. Under simulation the
        // `getrandom(2)` override makes that reproducible without any seed
        // being threaded here.
        let mut pass_raw = [0u8; PASS_RAW_LEN];
        use pulsebeam_runtime::rand::RngCore;
        pulsebeam_runtime::rand::os_rng().fill_bytes(&mut pass_raw);
        let pass = base32::encode(base32::Alphabet::Crockford, &pass_raw);
        IceCredentials {
            ufrag: self.encode(),
            pass,
        }
    }
}

#[cfg(test)]
mod tests {
    // Tests assert by panicking; the process ending is the mechanism.
    // Convenience only: a test is not a shard, so nothing here is
    // cross-core. See crates/pulsebeam/docs/thread-per-core.md.
    use super::*;

    #[test]
    fn encode_length_is_16() {
        let u = IceUfrag::new(0, 0, WireIceToken::from_raw(0), 0);
        assert_eq!(u.encode().len(), 16);
    }

    #[test]
    fn roundtrip() {
        let orig = IceUfrag::new(0xabc, 0x1234, WireIceToken::from_raw(0x0070_3039), 42);
        let decoded = IceUfrag::decode(&orig.encode()).unwrap();
        assert_eq!(decoded, orig);
    }

    #[test]
    fn decode_rejects_wrong_length() {
        assert!(IceUfrag::decode("TOOSHORT").is_none());
    }

    #[test]
    fn decode_rejects_unknown_version() {
        let u = IceUfrag::new(0, 0, WireIceToken::from_raw(0), 0);
        let mut encoded = u.encode();
        // Flip the high nibble of the first char to make version != 0.
        // Crockford '1' encodes as 0x01, so replacing the first char with
        // a value whose high nibble is non-zero is simplest via raw bytes.
        let raw = base32::decode(base32::Alphabet::Crockford, &encoded).unwrap();
        let mut bad = raw;
        bad[0] = 0x10; // version = 1
        encoded = base32::encode(base32::Alphabet::Crockford, &bad);
        assert!(IceUfrag::decode(&encoded).is_none());
    }

    #[test]
    fn ice_creds_ufrag_and_pass_lengths() {
        let u = IceUfrag::new(1, 2, WireIceToken::from_raw(3), 5);
        let creds = u.into_ice_creds();
        assert_eq!(creds.ufrag.len(), 16);
        assert_eq!(creds.pass.len(), 24); // 15 bytes → 24 Crockford chars
        assert!(creds.pass.len() >= 22); // RFC 8445 minimum
    }

    #[test]
    fn opaque_token_preserves_every_bit() {
        let u = IceUfrag::new(0, 0, WireIceToken::from_raw(u32::MAX), 0);
        let decoded = IceUfrag::decode(&u.encode()).unwrap();
        assert_eq!(decoded.token(), WireIceToken::from_raw(u32::MAX));
    }

    #[test]
    fn matches_shared_crate_encoding_for_the_same_fields() {
        let u = IceUfrag::new(0xabc, 0x1234, WireIceToken::from_raw(0x0070_3039), 42);
        let shared = pulsebeam_steer::ufrag::IceUfrag::new(
            0xabc,
            0x1234,
            WireIceToken::from_raw(0x0070_3039),
            42,
        );
        assert_eq!(u.encode().as_bytes(), shared.encode_ascii().as_slice());
    }
}
