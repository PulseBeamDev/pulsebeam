use alloc::string::String;

macro_rules! opaque_id {
    ($(#[$attribute:meta])* $name:ident) => {
        $(#[$attribute])*
        #[derive(Clone, Hash, PartialEq, Eq)]
        pub struct $name(String);

        impl $name {
            pub fn as_str(&self) -> &str {
                &self.0
            }

            #[allow(
                dead_code,
                reason = "TrackId is reserved for IDs forwarded from later signaling messages"
            )]
            pub(crate) fn from_server(value: String) -> Self {
                Self(value)
            }
        }

        impl AsRef<str> for $name {
            fn as_ref(&self) -> &str {
                self.as_str()
            }
        }
    };
}

opaque_id!(ParticipantId);
opaque_id!(
    #[derive(Debug)]
    ConnectionId
);

const ENTITY_ID_DIGITS: &[u8] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

impl ConnectionId {
    pub(crate) fn from_native_response(value: String) -> Option<Self> {
        // Treat the admission reply as the identity authority, but never copy
        // arbitrary response text into the support report.
        let payload = value.strip_prefix("conn_0")?;
        (payload.len() == 26 && payload.bytes().all(|byte| ENTITY_ID_DIGITS.contains(&byte)))
            .then(|| Self::from_server(value))
    }

    pub(crate) fn from_lite_response(value: String) -> Option<Self> {
        let id = Self::from_native_response(value)?;
        let payload = id.as_str().strip_prefix("conn_0")?.as_bytes();
        let digit = |index| {
            let byte = payload.get(index)?;
            ENTITY_ID_DIGITS.iter().position(|symbol| symbol == byte)
        };
        // The encoded UUID is MSB first. Version 7 is bits 48..52,
        // RFC 4122 variant is bits 64..66, and the final symbol has two zero pad bits.
        (digit(9)? & 0b11 == 0b01
            && digit(10)? & 0b11000 == 0b11000
            && digit(12)? & 0b1 == 0b1
            && digit(13)? & 0b10000 == 0
            && digit(25)? & 0b11 == 0)
            .then_some(id)
    }
}
opaque_id!(TrackId);

#[cfg(test)]
mod tests {
    use alloc::string::ToString;

    use super::*;

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn lite_connection_id_matches_canonical_uuid_v7() {
        use pulsebeam_core::identity::ConnectionId as Canonical;

        let canonical = Canonical::from_bytes([
            42, 38, 79, 120, 55, 23, 117, 138, 132, 158, 17, 7, 240, 100, 173, 212,
        ])
        .as_str();
        assert!(ConnectionId::from_lite_response(canonical.clone()).is_some());
        for offset in 5..canonical.len() {
            for replacement in ENTITY_ID_DIGITS.iter().copied().chain(*b"ojI") {
                let mut mutated = canonical.clone().into_bytes();
                mutated[offset] = replacement;
                let value = String::from_utf8(mutated).unwrap();
                let expected = value
                    .parse::<Canonical>()
                    .is_ok_and(|parsed| parsed.as_str() == value);
                assert_eq!(
                    ConnectionId::from_lite_response(value.clone()).is_some(),
                    expected,
                    "{value}"
                );
            }
        }
    }

    #[test]
    fn server_values_are_preserved_exactly() {
        let value = "not/a canonical id".to_string();
        let id = ConnectionId::from_server(value.clone());

        assert_eq!(id.as_str(), value);
        assert!(id == id.clone());
    }
}
