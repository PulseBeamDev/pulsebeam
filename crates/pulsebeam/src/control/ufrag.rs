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

pub(crate) fn credentials(
    cluster: u16,
    node: u16,
    binding: crate::SocketBinding,
) -> IceCredentials {
    use pulsebeam_runtime::rand::RngCore;
    // RFC 8445 requires independent entropy in both credentials, even though
    // the public binding alone is sufficient to select a candidate socket.
    let mut nonce = [0; 5];
    let mut secret = [0; 20];
    let mut rng = pulsebeam_runtime::rand::os_rng();
    rng.fill_bytes(&mut nonce);
    rng.fill_bytes(&mut secret);
    let hint = pulsebeam_steer::IceUfrag::new(cluster, node, binding, nonce);
    IceCredentials {
        ufrag: hint.encode_ascii().into_iter().map(char::from).collect(),
        pass: base32::encode(base32::Alphabet::Crockford, &secret),
    }
}

#[cfg(test)]
#[test]
fn credentials_bind_the_socket_not_the_secret() {
    let binding = crate::SocketBinding::new(crate::SocketId::new(3), u64::MAX);
    let first = credentials(1, 2, binding);
    let second = credentials(1, 2, binding);
    assert_ne!(first.ufrag, second.ufrag);
    assert_eq!(
        pulsebeam_steer::IceUfrag::decode_ascii(first.ufrag.as_bytes())
            .unwrap()
            .binding(),
        binding
    );
    assert_eq!(first.pass.len(), 32);
    assert_ne!(first.pass, second.pass);
}
