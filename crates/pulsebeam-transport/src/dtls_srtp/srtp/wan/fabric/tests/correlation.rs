use super::*;
use pulsebeam_core::{
    packet::GenericNack,
    rtcp::{
        self, ReportBlock,
        ccfb::{self, Status},
    },
};

const MEDIA: u32 = BINDING.primary;
const REPORTER: u32 = Role::Server.reporter();

fn pair(first: u64, next: u64) -> (Association, Association) {
    let mut tx = association(Role::Client, Budget::MAX);
    tx.install(Instant::now(), Direction::Send, BINDING)
        .unwrap();
    for id in [MEDIA, u32::MAX] {
        tx.send.seed(NonZeroU32::new(id).unwrap(), first);
        let Some(Stream::Send { counter, .. }) = tx.send.active_mut(id) else {
            panic!()
        };
        *counter = super::super::super::Counter::at(next);
    }
    (tx, association(Role::Server, Budget::MAX))
}

fn report(blocks: &[(u32, u32)]) -> Vec<u8> {
    let count = u8::try_from(blocks.len()).unwrap();
    let mut bytes = vec![
        0x80 | count,
        201,
        0,
        count.checked_mul(6).unwrap().checked_add(1).unwrap(),
    ];
    bytes.extend(REPORTER.to_be_bytes());
    for &(ssrc, highest_sequence) in blocks {
        let block = ReportBlock {
            ssrc,
            highest_sequence,
            fraction_lost: 0,
            cumulative_lost: 0,
            jitter: 0,
            last_sender_report: 0,
            delay_since_last_sender_report: 0,
        };
        bytes.extend(&block.receiver_report(REPORTER)[8..]);
    }
    rtcp::append_cname(&mut bytes, REPORTER, b"opaque").unwrap();
    bytes
}

fn open(tx: &mut Association, rx: &mut Association, plain: &[u8]) -> Result<Control, Error> {
    let wire = rx.seal_rtcp(plain).unwrap();
    tx.open_rtcp(Instant::now(), tx.peer(), &wire.bytes)
}

#[test]
fn repeated_highest_lifts_both_wraps_and_rejects_reordered_snapshots() {
    let wrap = 1_u64 << 32;
    let (mut tx, mut rx) = pair(3, wrap + 65546);
    let Some(Stream::Send { anchor, .. }) = tx.send.active_mut(MEDIA) else {
        panic!()
    };
    *anchor = wrap - 4;
    let mut rr = report(&[(MEDIA, 4)]);
    rr.extend(GenericNack::encode(REPORTER, MEDIA, 65535, 0b101));
    let older = rx.seal_rtcp(&rr).unwrap();
    assert_eq!(
        open(&mut tx, &mut rx, &rr).unwrap().feedback,
        [wrap - 1, wrap, wrap + 2].map(|index| Feedback::Nack { ssrc: MEDIA, index })
    );
    assert!(matches!(
        tx.open_rtcp(Instant::now(), tx.peer(), &older.bytes),
        Err(Error::Protection(SrtpError::Replay))
    ));
    let mut split = report(&[(MEDIA, 4)]);
    split.extend(ccfb::encode(REPORTER, MEDIA, 65535, 77, 3, std::iter::empty()).unwrap());
    assert_eq!(
        open(&mut tx, &mut rx, &split).unwrap().feedback,
        [wrap - 1, wrap, wrap + 1].map(|index| Feedback::Metric {
            ssrc: MEDIA,
            index,
            timestamp: 77,
            status: Status::NotReceived
        })
    );
    let mut later = report(&[(MEDIA, 65540)]);
    later.extend(GenericNack::encode(REPORTER, MEDIA, 2, 0));
    assert_eq!(
        open(&mut tx, &mut rx, &later).unwrap().feedback,
        [Feedback::Nack {
            ssrc: MEDIA,
            index: wrap + 65538
        }]
    );
    assert!(open(&mut tx, &mut rx, &rr).is_err());
}

#[test]
fn invalid_last_position_or_pair_rolls_back_all_sources() {
    let (mut tx, mut rx) = pair(1, 70001);
    let repair = u32::MAX;
    let nack = GenericNack::encode(REPORTER, MEDIA, 2, 0);
    for mut bytes in [
        report(&[]),
        report(&[(MEDIA, 3), (MEDIA, 3)]),
        report(&[(MEDIA, 70001)]),
        report(&[(repair, 3)]),
    ] {
        bytes.extend(nack);
        assert!(open(&mut tx, &mut rx, &bytes).is_err());
    }
    for bad in [
        GenericNack::encode(REPORTER, MEDIA, 3, 1).to_vec(),
        ccfb::encode(REPORTER, repair, 3, 0, 2, std::iter::empty()).unwrap(),
        GenericNack::encode(1, MEDIA, 3, 0).to_vec(),
    ] {
        let mut bytes = report(&[(MEDIA, 65539), (repair, 65539)]);
        bytes.extend(nack);
        bytes.extend(bad);
        assert!(open(&mut tx, &mut rx, &bytes).is_err());
        assert_eq!(tx.last_snapshot, None);
    }
    let mut good = report(&[(MEDIA, 3), (repair, 3)]);
    good.extend(nack);
    good.extend(ccfb::encode(REPORTER, repair, 3, 0, 1, std::iter::empty()).unwrap());
    good.extend(GenericNack::encode(REPORTER, repair, 3, 0));
    assert_eq!(
        open(&mut tx, &mut rx, &good).unwrap().feedback,
        [
            Feedback::Nack {
                ssrc: MEDIA,
                index: 2
            },
            Feedback::Metric {
                ssrc: repair,
                index: 3,
                timestamp: 0,
                status: Status::NotReceived
            }
        ]
    );
    tx.retire(Instant::now(), MEDIA);
    assert!(open(&mut tx, &mut rx, &good).unwrap().feedback.is_empty());
}

#[test]
fn anchor_bound_stops_before_commit_unless_a_report_advances_it() {
    let last = (1_u64 << 32) + 9;
    for progress in [false, true] {
        let (mut tx, mut rx) = pair(10, last);
        assert_eq!(
            tx.seal_rtp(Instant::now(), MEDIA, original(b"last"), None)
                .unwrap()
                .index,
            last
        );
        if progress {
            open(&mut tx, &mut rx, &report(&[(MEDIA, 11)])).unwrap();
        }
        let attempt = tx.seal_rtp(Instant::now(), MEDIA, original(b"next"), None);
        if progress {
            assert_eq!(attempt.unwrap().index, last + 1);
        } else {
            assert!(matches!(attempt, Err(Error::Exhausted)));
            assert_eq!(tx.send.next(MEDIA), Some(last + 1));
            assert!(tx.exhausted());
        }
    }
}
