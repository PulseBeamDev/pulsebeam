use super::*;

#[test]
fn control_frame_reports_only_full_write_and_keeps_original_partial_deadline() {
    let body = [9; 32];
    let encoded = frame::encode(Kind::Attach, &body, Direction::Client, Phase::Bootstrap).unwrap();
    let now = Instant::now();
    let mut client = ControlFrames::new(Direction::Client);
    client.offer(Kind::Attach, &body, Phase::Bootstrap).unwrap();
    assert_eq!(
        client.offer(Kind::Attach, &body, Phase::Bootstrap),
        Err(Error::Backpressure)
    );

    let mut server = ControlFrames::new(Direction::Server);
    let header = server.read_limit(now).unwrap();
    let (head, tail) = encoded.split_at(header);
    assert_eq!(
        client.write_with(now, |wire| {
            assert_eq!(wire, encoded);
            Ok(head.len())
        }),
        Ok(Write::Pending)
    );
    assert!(server.push(head, Phase::Bootstrap, now).unwrap().is_none());
    let deadline = now.checked_add(PARTIAL_TIMEOUT).unwrap();
    let just_before = deadline.checked_sub(Duration::from_nanos(1)).unwrap();
    assert_eq!(server.deadline(), Some(deadline));
    let (tag, body_bytes) = tail.split_at(server.read_limit(just_before).unwrap());
    assert!(
        server
            .push(tag, Phase::Bootstrap, just_before)
            .unwrap()
            .is_none()
    );
    assert_eq!(server.read_limit(just_before), Ok(body_bytes.len()));
    assert_eq!(server.deadline(), Some(deadline));
    assert_eq!(server.read_limit(deadline), Err(Error::PartialTimeout));

    assert_eq!(
        client.write_with(just_before, |wire| {
            assert_eq!(wire, tail);
            Ok(wire.len())
        }),
        Ok(Write::Admitted {
            kind: Kind::Attach,
            at: just_before,
        })
    );
    assert_eq!(
        client.write_with(just_before, |_| panic!()),
        Ok(Write::Empty)
    );
    let complete = server
        .push(body_bytes, Phase::Bootstrap, just_before)
        .unwrap()
        .unwrap();
    assert_eq!(complete.kind, Kind::Attach);
    assert_eq!(complete.body, body);
    assert_eq!(server.deadline(), None);
}
