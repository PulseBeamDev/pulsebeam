use alloc::vec::Vec;

use super::*;

const CLOCK: Clock<'static> = Clock {
    id: "camera",
    epoch: 7,
};

fn hex(text: &str) -> Result<Vec<u8>, &'static str> {
    let (pairs, remainder) = text.as_bytes().as_chunks::<2>();
    if !remainder.is_empty() {
        return Err("odd number of hex digits");
    }
    pairs
        .iter()
        .map(|pair| {
            let pair = core::str::from_utf8(pair).map_err(|_| "not UTF-8")?;
            u8::from_str_radix(pair, 16).map_err(|_| "not hex")
        })
        .collect()
}

fn fixture(bytes: &[u8], header: Header<'_>, payload: &[u8]) -> Result<(), Error> {
    let clock = header.capture.map(|capture| capture.clock);
    let decoded = Record::decode(bytes, clock)?;
    assert_eq!(decoded.header(), header);
    assert_eq!(decoded.bytes(), payload);
    let created = Record::new(header, payload, clock)?;
    assert_eq!(created, decoded);
    let mut output = [0x5a; MAX_RECORD_BYTES + 1];
    let len = created.write(&mut output)?;
    assert_eq!(created.encoded_len(), bytes.len());
    assert_eq!(output.get(..len), Some(bytes));
    assert_eq!(output.get(len), Some(&0x5a));
    Ok(())
}

fn header(unit_seq: u64, index: u16, count: u16, unit_len: u32) -> Header<'static> {
    Header {
        unit_seq,
        index,
        count,
        unit_len,
        capture: None,
    }
}

#[test]
fn embedded_descriptor_is_not_a_payload() -> Result<(), &'static str> {
    let endpoint = hex("5044010400000000000000000000000100000000000003c00000")?;
    assert_eq!(Record::decode(&endpoint, None), Err(Error::Flags));
    assert_eq!(wire_identity(&endpoint), Err(Error::Flags));
    Ok(())
}

#[test]
fn clock_fields_fit_with_a_maximum_fragment() -> Result<(), Error> {
    let mut header = header(42, 0, 1, 1_024);
    header.capture = Some(Capture {
        clock: CLOCK,
        nanos: -4,
        uncertainty_ns: Some(12),
    });
    let payload = [0x61; FRAGMENT_BYTES];
    let record = Record::new(header, &payload, Some(CLOCK))?;
    let mut out = [0; MAX_RECORD_BYTES];
    assert_eq!(record.write(&mut out)?, MAX_RECORD_BYTES);
    assert_eq!(out.get(3), Some(&3));
    assert_eq!(Record::decode(&out, Some(CLOCK)), Ok(record));
    assert_eq!(Record::decode(&out, None), Err(Error::Clock));
    Ok(())
}

#[test]
fn appendix_b_r0_through_r5() -> Result<(), &'static str> {
    let r0 = hex("50440100000000000000000000000001000000000000")?;
    let r1 = hex("50440100000000000000000100000001000300000003616263")?;
    let r2 = hex("5044010300000000000000020000000100010000000100000000075bcd15000186a0ff")?;
    let mut r3 = hex("50440100000000000000000300000002040000000401")?;
    r3.extend([0x61; 1_024]);
    let r4 = hex("5044010000000000000000030001000200010000040162")?;
    let r5 = hex("50440101000000000000000400000001000000000000ffffffffffffffff")?;
    assert_eq!(
        [r0.len(), r1.len(), r2.len(), r3.len(), r4.len(), r5.len()],
        [22, 25, 35, 1_046, 23, 30]
    );

    fixture(&r0, header(0, 0, 1, 0), b"").map_err(|_| "R0")?;
    fixture(&r1, header(1, 0, 1, 3), b"abc").map_err(|_| "R1")?;
    let captured = Header {
        capture: Some(Capture {
            clock: CLOCK,
            nanos: 123_456_789,
            uncertainty_ns: Some(100_000),
        }),
        ..header(2, 0, 1, 1)
    };
    fixture(&r2, captured, &[0xff]).map_err(|_| "R2")?;
    fixture(&r3, header(3, 0, 2, 1_025), &[b'a'; 1_024]).map_err(|_| "R3")?;
    fixture(&r4, header(3, 1, 2, 1_025), b"b").map_err(|_| "R4")?;
    fixture(
        &r5,
        Header {
            capture: Some(Capture {
                clock: CLOCK,
                nanos: -1,
                uncertainty_ns: None,
            }),
            ..header(4, 0, 1, 0)
        },
        b"",
    )
    .map_err(|_| "R5")?;

    assert_eq!(Record::decode(&r2, None), Err(Error::Clock));
    assert_eq!(
        wire_identity(&r2),
        Ok(FragmentIdentity {
            unit_seq: captured.unit_seq,
            index: 0,
            count: 1
        })
    );
    assert_eq!(
        Record::new(captured, &[0xff], Some(Clock { epoch: 8, ..CLOCK })),
        Err(Error::Clock)
    );
    let mut illegal_flags = r2.clone();
    *illegal_flags.get_mut(3).ok_or("R2 flags")? = 2;
    assert_eq!(
        Record::decode(&illegal_flags, Some(CLOCK)),
        Err(Error::Flags)
    );
    let mut trailing = r2.clone();
    trailing.push(0);
    assert_eq!(Record::decode(&trailing, Some(CLOCK)), Err(Error::Length));
    assert_eq!(wire_identity(&trailing), Err(Error::Length));
    for len in 0..r2.len() {
        let prefix = r2.get(..len).ok_or("prefix")?;
        assert!(Record::decode(prefix, Some(CLOCK)).is_err());
        assert!(wire_identity(prefix).is_err());
    }
    let mut invalid_index = r4.clone();
    *invalid_index.get_mut(13).ok_or("R4 index")? = 2;
    assert_eq!(
        Record::decode(&invalid_index, None),
        Err(Error::FragmentIndex)
    );
    let mut invalid_length = r4;
    *invalid_length.get_mut(21).ok_or("R4 unit length")? = 0;
    assert_eq!(
        Record::decode(&invalid_length, None),
        Err(Error::FragmentCount)
    );
    Ok(())
}

#[test]
fn appendix_a_data_payloads_have_matching_labels_markers_and_lengths() -> Result<(), &'static str> {
    // D1–D4 and N1 have exactly a 24-byte RTP envelope. Their canonical RTP
    // envelope and the D2 -> N1 rewrite are also tested by pulsebeam-core.
    let d1 = hex("50440100000000000000ffff00000001000000000000")?;
    let d2_n1 = hex("504401000000000000010000000000010005000000056162636465")?;
    let mut d3 = hex("50440100000000000001000100000002040000000401")?;
    d3.extend([0x61; 1_024]);
    let d4 = hex("5044010000000000000100010001000200010000040162")?;
    for (bytes, label, marker) in [
        (d1, 65_535, true),
        (d2_n1, 65_536, true),
        (d3, 65_537, false),
        (d4, 65_537, true),
    ] {
        let record = Record::decode(&bytes, None).map_err(|_| "Appendix A DATA payload")?;
        assert_eq!(record.header().unit_seq, label);
        assert_eq!(record.final_fragment(), marker);
    }
    Ok(())
}

#[test]
fn maximum_unit_and_metadata_round_trip_without_touching_short_output() -> Result<(), Error> {
    let payload = [0x42; 1_024];
    let mut output = [0x5a; MAX_RECORD_BYTES];
    assert_eq!(fragment_count(0), Ok(1));
    assert_eq!(fragment_count(1_024), Ok(1));
    assert_eq!(fragment_count(1_025), Ok(2));
    assert_eq!(fragment_count(MAX_UNIT_BYTES), Ok(64));
    assert_eq!(fragment_count(MAX_UNIT_BYTES + 1), Err(Error::UnitLength));
    for index in 0..MAX_FRAGMENTS {
        let header = Header {
            capture: Some(Capture {
                clock: CLOCK,
                nanos: i64::MIN,
                uncertainty_ns: Some(u32::MAX),
            }),
            ..header(u64::MAX, index, 64, 65_536)
        };
        let record = Record::new(header, &payload, Some(CLOCK))?;
        let mut short = [0x5a; MAX_RECORD_BYTES - 1];
        assert_eq!(record.write(&mut short), Err(Error::Length));
        assert_eq!(short, [0x5a; MAX_RECORD_BYTES - 1]);
        assert_eq!(record.write(&mut output), Ok(MAX_RECORD_BYTES));
        assert_eq!(Record::decode(&output, Some(CLOCK)), Ok(record));
    }
    Ok(())
}
