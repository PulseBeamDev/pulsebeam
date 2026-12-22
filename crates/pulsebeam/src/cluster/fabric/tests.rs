use super::*;

const HELLO: &[u8] = b"\0\0\0\x0a\x0a\x08\x10\x0a\x18\x88\x27\x20\xd0\x09";

#[test]
fn rfc_examples_are_independent_of_read_boundaries() {
    let install =
        b"\0\0\0\x13\x32\x11\x08\x01\x15\x78\x56\x34\x12\x1d\x79\x56\x34\x12\x25\x04\0\0\0";
    let select =
        b"\0\0\0\x13\x32\x11\x08\x01\x15\x78\x56\x34\x12\x1d\x79\x56\x34\x12\x25\x05\0\0\0";
    let replace =
        b"\0\0\0\x13\x32\x11\x08\x01\x15\x89\x67\x45\x23\x1d\x8a\x67\x45\x23\x25\x05\0\0\0";
    let withdraw = b"\0\0\0\x04\x32\x02\x08\x01";
    let bytes = [HELLO, install, select, replace, withdraw].concat();
    let demand = |primary_ssrc, rtx_ssrc, selection| {
        Body::Demand(Demand {
            declaration_id: 1,
            primary_ssrc,
            rtx_ssrc,
            selection,
        })
    };
    let hello = Body::Hello(Hello {
        version: 0,
        node: 10,
        udp_port: 5000,
        receive_limit: 1232,
    });
    let explicit = b"\0\0\0\x0c\x0a\x0a\x08\x00\x10\x0a\x18\x88\x27\x20\xd0\x09";
    assert_eq!(decode(&mut explicit.as_slice()), Ok(Some(hello.clone())));
    let expected = [
        hello,
        demand(0x12345678, 0x12345679, 4),
        demand(0x12345678, 0x12345679, 5),
        demand(0x23456789, 0x2345678a, 5),
        demand(0, 0, 0),
    ];
    for split in 0..=bytes.len() {
        let (first, second) = bytes.split_at(split);
        let mut stream = Inbound::new(
            NonZeroU64::new(10).unwrap(),
            NonZeroU16::new(5000).unwrap(),
            Budget::MAX,
        );
        let mut pending = Vec::new();
        let mut actual = Vec::new();
        for chunk in [first, second] {
            pending.extend_from_slice(chunk);
            let mut remaining = pending.as_slice();
            while let Some(record) = stream.receive(&mut remaining).unwrap() {
                actual.push(record);
            }
            pending = remaining.to_vec();
        }
        assert_eq!(actual, expected);
        assert!(pending.is_empty());
    }
}

#[test]
fn hello_is_first_unique_and_bound_to_the_provisioned_peer() {
    let inbound = || {
        Inbound::new(
            NonZeroU64::new(10).unwrap(),
            NonZeroU16::new(5000).unwrap(),
            Budget::MAX,
        )
    };
    for (node, udp_port, receive_limit) in [(11, 5000, 1232), (10, 5001, 1232), (10, 5000, 1231)] {
        let bytes = encode(Body::Hello(Hello {
            version: 0,
            node,
            udp_port,
            receive_limit,
        }))
        .unwrap();
        assert_eq!(
            inbound().receive(&mut bytes.as_slice()),
            Err(Error::InvalidHello)
        );
    }
    let alive = encode(Body::Alive(Alive {})).unwrap();
    assert_eq!(
        inbound().receive(&mut alive.as_slice()),
        Err(Error::InvalidHello)
    );
    let mut stream = inbound();
    assert!(matches!(
        stream.receive(&mut &*HELLO),
        Ok(Some(Body::Hello(_)))
    ));
    assert_eq!(stream.receive(&mut &*HELLO), Err(Error::InvalidHello));
}

#[test]
fn length_limits_and_proto3_unknown_fields() {
    for len in [0u32, 65537, u32::MAX] {
        assert_eq!(
            decode(&mut len.to_be_bytes().as_slice()),
            Err(Error::Length)
        );
    }
    // Alive plus an unknown length-delimited field of 65530 octets.
    let mut frame = vec![0, 1, 0, 0, 0x12, 0, 0x3a, 0xfa, 0xff, 3];
    frame.resize(MAX_FRAME, 0);
    let (mut partial, _) = frame.split_at(MAX_FRAME - 1);
    assert_eq!(decode(&mut partial), Ok(None));
    assert_eq!(partial.len(), MAX_FRAME - 1);
    assert_eq!(
        decode(&mut frame.as_slice()),
        Ok(Some(Body::Alive(Alive {})))
    );
    assert_eq!(
        decode(&mut b"\0\0\0\x02\x3a\0".as_slice()),
        Err(Error::MissingBody)
    );
    assert_eq!(
        decode(&mut b"\0\0\0\x01\x12".as_slice()),
        Err(Error::Protobuf)
    );
}

#[test]
fn structural_rules_apply_to_decoded_values_in_both_directions() {
    let links = Links {
        owner: 1,
        incarnation: 1,
        serial: 1,
        neighbor: vec![2, 3],
        cost: vec![0, 65535],
        attachment: vec![4],
    };
    let interest = Interest {
        owner: 1,
        namespace_id: "room".into(),
        expression: "robot/**/cam*".into(),
        present: true,
        ..Default::default()
    };
    let declare = Declare {
        declaration_id: 1,
        origin: 1,
        publication_id: 0x019a01bd1e2770008000000000000001_u128
            .to_be_bytes()
            .to_vec(),
        namespace_id: "room".into(),
        key: "robot/camera".into(),
        primary_pt: 127,
        present: true,
        ingress: 0,
    };
    for body in [
        Body::Links(links.clone()),
        Body::Interest(interest.clone()),
        Body::Declare(declare.clone()),
    ] {
        let bytes = encode(body.clone()).unwrap();
        assert_eq!(decode(&mut bytes.as_slice()), Ok(Some(body)));
    }
    for body in [
        Body::Links(Links {
            neighbor: vec![2, 2],
            ..links.clone()
        }),
        Body::Links(Links {
            cost: vec![1],
            ..links
        }),
        Body::Interest(Interest {
            publication_id: declare.publication_id.clone(),
            ..interest
        }),
        Body::Declare(Declare {
            publication_id: vec![1; 16],
            ..declare.clone()
        }),
        Body::Declare(Declare {
            key: "a/**".into(),
            ..declare
        }),
        Body::Hello(Hello {
            version: 1,
            node: 10,
            udp_port: 5000,
            receive_limit: 1232,
        }),
        Body::Demand(Demand::default()),
    ] {
        let bytes = wire::Envelope {
            body: Some(body.clone()),
        }
        .encode_to_vec();
        let mut frame = u32::try_from(bytes.len()).unwrap().to_be_bytes().to_vec();
        frame.extend(bytes);
        assert_eq!(
            encode(body).unwrap_err(),
            decode(&mut frame.as_slice()).unwrap_err()
        );
    }
}
