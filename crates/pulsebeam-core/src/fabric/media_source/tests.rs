use super::*;
use crate::fabric::canonical::{Budget, Dependencies, Position as OriginalPosition, Repair};

#[test]
fn native_positions_commit_only_after_admission_and_never_wrap() {
    let budget = Budget::new(512).unwrap();
    let last = (1u64 << 48) - 1;
    let start = OriginalPosition::new(last - 1).unwrap();
    for disabled in [Profile::Vp8, Profile::Vp9, Profile::Opaque] {
        assert!(NativeSource::media(disabled, start, budget, Repair::Required).is_err());
    }
    let mut source = NativeSource::media(Profile::Av1, start, budget, Repair::Required).unwrap();
    let dd = Dependencies::new(1, &[0x80, 0, 1, 0x26]).unwrap();
    let payload = |n| bytes::Bytes::from(vec![1; n]);
    assert_eq!(
        source.admit_media(10, false, dd, payload(463)),
        Err(Rejected::Wire(WireError::Oversize))
    );
    let (head, sizes) = source.admit_media(10, false, dd, payload(462)).unwrap();
    assert_eq!(sizes.repair, Some(512));
    assert_eq!(head.header().position, start);
    assert!(!head.header().marker);
    assert_eq!(head.dependencies(), Ok(dd));
    let changed = Dependencies::new(2, &[0x40, 0, 1]).unwrap();
    assert_eq!(
        source.admit_media(10, true, changed, payload(1)),
        Err(Rejected::Conflict)
    );
    let end = Dependencies::new(1, &[0x40, 0, 1, 0x26]).unwrap();
    let (tail, _) = source.admit_media(10, true, end, payload(1)).unwrap();
    assert_eq!(tail.header().position.get(), last);
    assert!(tail.header().marker);
    assert_eq!(tail.header().timestamp, head.header().timestamp);
    assert_eq!(
        source.admit_media(20, true, end, payload(1)),
        Err(Rejected::Fenced)
    );
}

#[test]
fn native_datagrams_are_whole_and_use_an_admission_clock() {
    let now = Instant::now();
    let later = now + Duration::from_millis(1);
    let mut source =
        NativeSource::datagrams(0.into(), Budget::MAX, Repair::Optional, now, u32::MAX);
    let none = Dependencies::NONE;
    let payload = bytes::Bytes::from_static(b"opaque\x00data");
    assert_eq!(
        source.admit_datagram(now, none, bytes::Bytes::new()),
        Err(Rejected::Wire(WireError::PayloadLength))
    );
    let partial = Dependencies::new(1, &[0x80, 0, 0]).unwrap();
    assert_eq!(
        source.admit_datagram(later, partial, payload.clone()),
        Err(Rejected::Wire(WireError::ExtensionValue))
    );
    let (packet, sizes) = source
        .admit_datagram(now, none, vec![1; 1192].into())
        .unwrap();
    assert_eq!(packet.header().position.get(), 0);
    assert_eq!(packet.header().timestamp, u32::MAX);
    assert_eq!(sizes.primary, 1232);
    assert_eq!(sizes.repair, None);
    let dd = Dependencies::new(1, &[0xc0, 0, 0]).unwrap();
    for n in [1, 2] {
        let (image, _) = source.admit_datagram(later, dd, payload.clone()).unwrap();
        assert_eq!(image.header().position.get(), n);
        assert!(image.header().marker);
        assert_eq!(image.header().timestamp, 89);
        assert_eq!(image.payload(), payload.as_ref());
        assert_eq!(image.dependencies(), Ok(dd));
        assert_eq!(
            source.admit_datagram(now, none, payload.clone()),
            Err(Rejected::Stale)
        );
    }
}

impl MediaIdentity<OwnedPacket> {
    fn admit(
        &mut self,
        now: Instant,
        arrival: Instant,
        low: u16,
        input: Input<'_>,
    ) -> Result<Admission<OwnedPacket>, Rejected> {
        self.accept(now, arrival, Position::LowSequence(low), input)
    }

    fn accept(
        &mut self,
        now: Instant,
        arrival: Instant,
        position: Position,
        input: Input<'_>,
    ) -> Result<Admission<OwnedPacket>, Rejected> {
        self.admit_with(
            now,
            arrival,
            position,
            input,
            |_, image| image,
            |image| image,
        )
    }
}

fn source(positions: u16, anchors: Anchors) -> MediaIdentity<OwnedPacket> {
    MediaIdentity::new(
        Profile::H264,
        anchors,
        Limits {
            positions: NonZeroU16::new(positions).unwrap(),
            max_age: Duration::from_millis(120),
            max_idle: Duration::from_secs(2),
        },
    )
    .unwrap()
}

fn anchored(sequence: u64) -> Anchors {
    Anchors {
        sequence: Some(sequence),
        timestamp: None,
    }
}

fn media<'a>(repair: bool, timestamp: u32, extensions: &'a [Extension<'a>]) -> Input<'a> {
    Input::Media(MediaCopy {
        target_count: None,
        is_repair: repair,
        marker: true,
        timestamp,
        payload: b"opaque",
        extensions,
        extension_width: None,
    })
}

fn dd(value: &[u8]) -> Extension<'_> {
    Extension {
        kind: ExtensionKind::DependencyDescriptor,
        value,
    }
}

#[test]
fn verified_target_count_is_stable_and_invalid_vectors_do_not_claim_positions() {
    let mut source = source(8, Anchors::default());
    let now = Instant::now();
    let compact = [dd(&[0, 0, 1])];
    let explicit = [dd(&[0, 0, 2, 0x20])];
    let mut offer = |position, extensions: &[Extension<'_>], target_count| {
        let Input::Media(mut copy) = media(false, 1, extensions) else {
            unreachable!()
        };
        copy.target_count = target_count;
        let Admission::Media { packet, .. } =
            source.admit(now, now, position, Input::Media(copy))?
        else {
            unreachable!()
        };
        Ok(packet
            .dependencies()
            .map(crate::fabric::canonical::Dependencies::count))
    };
    assert_eq!(offer(1, &compact, None), Ok(Err(WireError::ExtensionValue)));
    assert_eq!(
        offer(2, &explicit, Some(2)),
        Err(Rejected::Wire(WireError::ExtensionValue))
    );
    assert_eq!(offer(2, &compact, Some(3)), Ok(Ok(3)));
    assert_eq!(offer(3, &compact, None), Ok(Ok(3)));
    assert_eq!(offer(5, &compact, None), Ok(Err(WireError::ExtensionValue)));
    assert_eq!(offer(6, &compact, None), Ok(Err(WireError::ExtensionValue)));
    assert_eq!(offer(7, &compact, Some(3)), Ok(Ok(3)));
    assert_eq!(offer(8, &[], None), Ok(Ok(0)));
    assert_eq!(offer(9, &compact, Some(2)), Err(Rejected::Conflict));
    assert_eq!(offer(10, &compact, Some(3)), Err(Rejected::Fenced));
}

#[test]
fn expired_repair_cannot_fence_the_live_target_layout() {
    let mut identity = source(8, Anchors::default());
    let first = Instant::now();
    let later = first + Duration::from_millis(121);
    let compact = [dd(&[0, 0, 1])];
    let described = |repair, count| {
        let Input::Media(mut copy) = media(repair, 500, &compact) else {
            unreachable!()
        };
        copy.target_count = Some(count);
        Input::Media(copy)
    };
    identity
        .admit(first, first, 1, described(false, 3))
        .unwrap();
    assert_eq!(
        identity.admit(later, later, 1, described(true, 2)),
        Err(Rejected::Stale)
    );
    identity
        .admit(later, later, 2, described(false, 3))
        .unwrap();
    assert_eq!(
        identity.admit(later, later, 2, described(true, 2)),
        Err(Rejected::Conflict)
    );
    assert!(identity.is_fenced());
}

#[test]
fn exhausted_original_position_ends_the_incarnation() {
    let now = Instant::now();
    let last = (1u64 << 48) - 1;
    for overflow in [
        Position::AuthenticatedPrimary(last + 1),
        Position::LowSequence(0),
        Position::CanonicalSequence(0),
    ] {
        let mut ledger = source(16, Anchors::default());
        let copy = || media(false, 500, &[]);
        assert!(matches!(
            ledger.accept(now, now, Position::AuthenticatedPrimary(last), copy()),
            Ok(Admission::Media {sequence, first:true, ..}) if sequence == last
        ));
        assert!(matches!(
            ledger.accept(now, now, overflow, copy()),
            Err(Rejected::Epoch)
        ));
        assert!(matches!(
            ledger.admit(now, now, 0, copy()),
            Err(Rejected::Fenced)
        ));
    }
}

#[test]
fn authenticated_primary_resumes_idle_without_reopening_old_positions() {
    let mut identity = source(8, Anchors::default());
    let now = Instant::now();
    let idle = now + Duration::from_secs(3);
    let mut admit = |at, position, input| identity.accept(at, at, position, input);
    assert!(matches!(
        admit(
            now,
            Position::AuthenticatedPrimary(65535),
            media(false, 500, &[])
        ),
        Ok(Admission::Media {
            sequence: 65535,
            ..
        })
    ));
    assert!(matches!(
        admit(idle, Position::LowSequence(0), media(true, 501, &[])),
        Err(Rejected::Epoch)
    ));
    assert!(matches!(
        admit(
            idle,
            Position::AuthenticatedPrimary(65536),
            Input::PrimaryPadding
        ),
        Err(Rejected::Epoch)
    ));
    assert!(matches!(
        admit(
            idle,
            Position::AuthenticatedPrimary(65534),
            media(false, 499, &[])
        ),
        Err(Rejected::Epoch)
    ));
    assert!(matches!(
        admit(
            idle,
            Position::AuthenticatedPrimary(65537),
            media(false, 502, &[])
        ),
        Ok(Admission::Media {
            sequence: 65537,
            ..
        })
    ));
    assert!(matches!(
        admit(idle, Position::LowSequence(0), media(true, 501, &[])),
        Err(Rejected::Stale)
    ));
    assert_eq!(identity.oldest(), 65537);
}

#[test]
fn canonical_sequence_retains_high_bits_across_wrap_and_rejects_window_jumps() {
    let mut identity = source(8, Anchors::default());
    let now = Instant::now();
    let mut admit = |raw| {
        identity.accept(
            now,
            now,
            Position::CanonicalSequence(raw),
            media(false, 500, &[]),
        )
    };
    assert!(matches!(
        admit(u32::MAX - 1),
        Ok(Admission::Media {
            sequence: 0xffff_fffe,
            ..
        })
    ));
    assert!(matches!(admit(0x7fff_fffe), Err(Rejected::Ambiguous)));
    assert!(matches!(admit(0x1_0000), Err(Rejected::Epoch)));
    assert!(matches!(
        admit(0),
        Ok(Admission::Media {
            sequence: 0x1_0000_0000,
            ..
        })
    ));
    assert!(matches!(
        admit(u32::MAX),
        Ok(Admission::Media {
            sequence: 0xffff_ffff,
            ..
        })
    ));
}

#[test]
fn canonical_primary_resumes_idle_without_reopening_old_positions() {
    let mut identity = source(8, Anchors::default());
    let now = Instant::now();
    let idle = now + Duration::from_secs(3);
    let mut admit =
        |at, raw, input| identity.accept(at, at, Position::CanonicalSequence(raw), input);
    assert!(admit(now, u32::MAX - 1, media(false, 500, &[])).is_ok());
    for (raw, input) in [
        (0, Input::PrimaryPadding),
        (0, media(true, 502, &[])),
        (u32::MAX - 1, media(false, 500, &[])),
        (u32::from(MAX_POSITIONS), media(false, 502, &[])),
    ] {
        assert!(matches!(admit(idle, raw, input), Err(Rejected::Epoch)));
    }
    assert!(matches!(
        admit(idle, 0, media(false, 502, &[])),
        Ok(Admission::Media {
            sequence: 0x1_0000_0000,
            ..
        })
    ));
    assert!(matches!(
        admit(idle, u32::MAX, media(false, 501, &[])),
        Err(Rejected::Stale)
    ));
}

#[test]
fn an_osn_alone_cannot_choose_the_primary_cycle() {
    let now = Instant::now();
    let mut source = source(8, Anchors::default());
    assert_eq!(
        source.admit(now, now, 0, media(true, 501, &[])),
        Err(Rejected::PreOrigin)
    );
    assert!(source.ledger.is_empty());
    for (index, timestamp) in [(65535, 500), (65537, 502)] {
        assert!(matches!(
            source.accept(now, now, Position::AuthenticatedPrimary(index), media(false, timestamp, &[])),
            Ok(Admission::Media { first: true, sequence, .. }) if sequence == index
        ));
    }
    let Admission::Media {
        sequence,
        packet,
        first: true,
        ..
    } = source.admit(now, now, 0, media(true, 501, &[])).unwrap()
    else {
        panic!("the primary cycle is now known");
    };
    assert_eq!(sequence, 65536);
    assert_eq!(packet.header().position.get(), sequence);
    assert!(matches!(
        source.accept(now, now, Position::AuthenticatedPrimary(sequence), media(false, 501, &[])),
        Ok(Admission::Media { first: false, packet: original, .. }) if original == packet
    ));
}

#[test]
fn rtx_first_freezes_image_but_later_primary_fixes_presence() {
    let now = Instant::now();
    let mut source = source(4, anchored(65534));
    let mut slab = vec![0; 64 * 1024];
    let Input::Media(mut copy) = media(true, 500, &[]) else {
        unreachable!()
    };
    slab[..copy.payload.len()].copy_from_slice(copy.payload);
    copy.payload = &slab[..copy.payload.len()];
    let input = Input::Media(copy);
    let first = source.admit(now, now, u16::MAX, input).unwrap();
    let Admission::Media {
        first: true,
        packet,
        sequence: 65535,
        arrival,
    } = first
    else {
        panic!("first RTX should use the known cycle: {first:?}");
    };
    assert_eq!(arrival, now);
    let frozen = packet;
    assert_ne!(frozen.payload().as_ptr(), slab.as_ptr());
    let retry = now + Duration::from_millis(1);
    let with_dd = [dd(&[0x80, 0, 1])];
    for (repair, extensions) in [(false, with_dd.as_slice()), (true, &[]), (false, &with_dd)] {
        let Admission::Media {
            first: false,
            sequence: 65535,
            arrival,
            packet,
        } = source
            .admit(retry, retry, u16::MAX, media(repair, 500, extensions))
            .unwrap()
        else {
            panic!("retry should reuse the first image");
        };
        assert_eq!(arrival, now);
        assert_eq!(packet, frozen);
        assert_eq!(packet.payload().as_ptr(), frozen.payload().as_ptr());
    }
    assert_eq!(frozen.extensions().count(), 0);
    assert!(matches!(
        source.admit(now, now, 0, media(false, 502, &[])),
        Ok(Admission::Media {
            first: true,
            sequence: 65536,
            ..
        })
    ));
    assert_eq!(
        source.admit(now, now, u16::MAX, media(false, 500, &[])),
        Err(Rejected::Conflict)
    );
    assert_eq!(
        source.admit(now, now, 1, media(false, 503, &[])),
        Err(Rejected::Fenced)
    );
}

#[test]
fn retries_compare_source_coordinates_before_clock_assignment() {
    let now = Instant::now();
    let mut identity = source(16, anchored(4));
    let position = Position::LowSequence(5);
    let later = now + Duration::from_millis(1);
    let mut calls = 0;
    for (at, repair, timestamp) in [
        (now, true, 30),
        (later, false, 30),
        (later, false, 0x8675_3090),
    ] {
        let admission = identity.admit_with(
            at,
            at,
            position,
            media(repair, timestamp, &[]),
            |sequence, image| {
                calls += 1;
                assert_eq!(sequence, 5);
                image.with_admitted_media_timestamp(0x8675_3090)
            },
            |image| image,
        );
        if timestamp != 30 {
            assert!(matches!(admission, Err(Rejected::Conflict)));
        } else {
            let Admission::Media {
                packet,
                sequence,
                arrival,
                first,
            } = admission.unwrap()
            else {
                panic!("expected media")
            };
            assert_eq!((sequence, arrival, first), (5, now, repair));
            assert_eq!(packet.header().timestamp, 0x8675_3090);
        }
    }
    assert_eq!(calls, 1);
}

#[test]
fn compatible_copies_cannot_extend_first_arrival_or_reopen_evicted_positions() {
    let now = Instant::now();
    let mut identity = source(4, Anchors::default());
    let position = Position::CanonicalSequence(30);
    let authored = || media(false, 500, &[]);
    let Admission::Media {
        sequence: 30,
        arrival,
        first: true,
        packet,
    } = identity.accept(now, now, position, authored()).unwrap()
    else {
        panic!("expected first original")
    };
    assert_eq!(arrival, now);
    assert_eq!(packet.payload(), b"opaque");
    assert_eq!(packet.header().timestamp, 500);
    let boundary = now + Duration::from_millis(120);
    assert!(
        matches!(identity.accept(boundary, boundary, position, media(true, 500, &[])), Ok(Admission::Media { sequence: 30, arrival, first: false, .. }) if arrival == now)
    );
    let expired = now + Duration::from_millis(121);
    assert_eq!(
        identity.accept(expired, expired, position, authored()),
        Err(Rejected::Stale)
    );
    assert!(matches!(
        identity.accept(
            expired,
            expired,
            Position::CanonicalSequence(34),
            media(false, 504, &[])
        ),
        Ok(Admission::Media {
            sequence: 34,
            first: true,
            ..
        })
    ));
    assert_eq!(identity.oldest(), 31);
    assert!(!identity.ledger.contains_key(&30));
    assert_eq!(
        identity.accept(expired, expired, position, authored()),
        Err(Rejected::Stale)
    );
}

#[test]
fn a_value_first_seen_on_repair_must_match_later_primary() {
    let now = Instant::now();
    let mut source = source(4, anchored(4));
    source.admit(now, now, 5, media(true, 30, &[])).unwrap();
    source
        .admit(now, now, 5, media(true, 30, &[dd(&[0x80, 0, 1])]))
        .unwrap();
    assert_eq!(
        source.admit(now, now, 5, media(false, 30, &[dd(&[0x80, 0, 2])])),
        Err(Rejected::Conflict)
    );
}

#[test]
fn wrap_window_ambiguity_and_idle_do_not_reopen_positions() {
    let now = Instant::now();
    let mut source = source(4, Anchors::default());
    source.admit(now, now, 1, media(false, 500, &[])).unwrap();
    assert_eq!(
        source.admit(now, now, u16::MAX, media(true, 500, &[])),
        Err(Rejected::PreOrigin)
    );
    assert_eq!(
        source.admit(now, now, 32769, media(true, 500, &[])),
        Err(Rejected::Ambiguous)
    );
    assert_eq!(
        source.admit(now, now, 4098, media(true, 500, &[])),
        Err(Rejected::Epoch)
    );
    for (seq, input) in [(2, Input::PrimaryPadding), (6, media(false, 503, &[]))] {
        source.admit(now, now, seq, input).unwrap();
    }
    assert_eq!(source.ledger.len(), 1);
    assert_eq!(
        source.admit(now, now, 2, media(true, 503, &[])),
        Err(Rejected::Stale)
    );
    let late = now + Duration::from_millis(121);
    assert_eq!(
        source.admit(late, late, 6, media(true, 503, &[])),
        Err(Rejected::Stale)
    );
    let idle = now + Duration::from_secs(3);
    assert_eq!(
        source.admit(idle, idle, 7, media(false, 503, &[])),
        Err(Rejected::Epoch)
    );
}

#[test]
fn padding_identity_and_current_wire_validation_precede_mutation() {
    let now = Instant::now();
    let mut source = source(4, Anchors::default());
    let empty = Input::Media(MediaCopy {
        target_count: None,
        is_repair: false,
        marker: false,
        timestamp: 25,
        payload: &[],
        extensions: &[],
        extension_width: None,
    });
    assert_eq!(
        source.admit(now, now, u16::MAX, empty),
        Err(Rejected::Wire(WireError::PayloadLength))
    );
    assert_eq!(source.window.high, None);
    assert!(source.ledger.is_empty());
    assert_eq!(
        source.admit(now, now, 0, Input::PrimaryPadding),
        Ok(Admission::Padding {
            sequence: 0,
            arrival: now,
            first: true,
        })
    );
    assert_eq!(
        source.admit(now, now, 0, Input::PrimaryPadding),
        Ok(Admission::Padding {
            sequence: 0,
            arrival: now,
            first: false,
        })
    );
    assert_eq!(
        source.admit(now, now, 0, media(false, 500, &[])),
        Err(Rejected::Conflict)
    );
    assert_eq!(
        source.admit(now, now, 1, Input::PrimaryPadding),
        Err(Rejected::Fenced)
    );
}

#[test]
fn primary_first_across_wrap_preserves_padding_hole_and_frozen_repair() {
    let now = Instant::now();
    let descriptor = [dd(&[0x80, 0, 1])];
    for order in [[u16::MAX, 0], [0, u16::MAX]] {
        let mut source = source(4, Anchors::default());
        let first = source
            .admit(now, now, u16::MAX - 1, media(false, 500, &descriptor))
            .unwrap();
        let Admission::Media { packet, .. } = first else {
            panic!("primary media expected");
        };
        let frozen = packet;
        for position in order {
            let input = match position {
                0 => media(false, 502, &[]),
                _ => Input::PrimaryPadding,
            };
            let admitted = source.admit(now, now, position, input).unwrap();
            match position {
                0 => assert!(matches!(
                    admitted,
                    Admission::Media {
                        sequence: 65536,
                        first: true,
                        ..
                    }
                )),
                _ => assert_eq!(
                    admitted,
                    Admission::Padding {
                        sequence: 65535,
                        arrival: now,
                        first: true,
                    }
                ),
            }
        }
        assert_eq!(
            source.admit(now, now, u16::MAX - 1, media(true, 500, &[dd(&[0x80, 0])])),
            Err(Rejected::Wire(WireError::ExtensionValue))
        );
        assert_eq!(
            source.admit(now, now, u16::MAX - 1, media(true, 500, &[])),
            Ok(Admission::Media {
                sequence: 65534,
                first: false,
                arrival: now,
                packet: frozen.clone()
            })
        );
        assert_eq!(frozen.extensions().next(), descriptor.first().copied());
        assert_eq!(
            source.admit(now, now, u16::MAX, media(true, 501, &[])),
            Err(Rejected::Conflict)
        );
    }
}

#[test]
fn authenticated_anchors_and_clock_ambiguity_leave_raw_timestamp_intact() {
    let now = Instant::now();
    let mut source = source(
        4,
        Anchors {
            sequence: Some(0xffff_ffff),
            timestamp: Some(0xffff_ffff),
        },
    );
    let first = source.admit(now, now, 1, media(false, 0, &[])).unwrap();
    assert!(
        matches!(first, Admission::Media { sequence: 0x1_0000_0001, packet, .. } if packet.header().position.get() == 0x1_0000_0001)
    );
    assert_eq!(source.extended_timestamp(0), Some(0x1_0000_0000));
    let half = 1 << 31;
    let tied = source.admit(now, now, 2, media(false, half, &[])).unwrap();
    assert!(matches!(tied, Admission::Media { packet, .. } if packet.header().timestamp == half));
    assert_eq!(source.extended_timestamp(0), None);
    assert!(source.admit(now, now, 3, media(false, 7, &[])).is_ok());
    assert_eq!(source.extended_timestamp(7), None);
}
