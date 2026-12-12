#![allow(
    clippy::arithmetic_side_effects,
    reason = "The bounded fixture and exact ledger arithmetic should fail on overflow, not clamp"
)]

use std::{
    collections::BTreeSet,
    time::{Duration, Instant},
};

use super::{ReceiveStream, ReceptionCounts};

const LOCAL_REPORTER: u32 = 0x1122_3344;
const REMOTE_SOURCE: u32 = 0xa1b2_c3d4;

struct Arrival {
    sequence: u64,
    timestamp: u64,
    at: Duration,
    repair: bool,
}

#[derive(Default)]
struct Ledger {
    arrivals: Vec<Arrival>,
    reported: usize,
    sender_report: Option<(u64, Duration)>,
}

impl Ledger {
    fn sequences(&self, end: usize) -> BTreeSet<u64> {
        self.arrivals[..end]
            .iter()
            .map(|packet| packet.sequence)
            .collect()
    }

    fn jitter(&self, clock_rate: u32) -> u32 {
        let mut highest = None;
        let mut transits = Vec::new();
        for packet in &self.arrivals {
            if highest.is_none_or(|sequence| packet.sequence > sequence) {
                highest = Some(packet.sequence);
                if !packet.repair {
                    let arrival_ticks =
                        packet.at.as_nanos() * u128::from(clock_rate) / 1_000_000_000;
                    transits.push(
                        i128::try_from(arrival_ticks).unwrap() - i128::from(packet.timestamp),
                    );
                }
            }
        }
        // Use the exact rational EWMA of transit changes, not the receiver's Q4 accumulator.
        // The trace's transit changes are chosen so Q4 rounding does not affect the comparison.
        let (numerator, denominator) = transits.windows(2).fold((0, 1), |(sum, scale), pair| {
            (15 * sum + pair[1].abs_diff(pair[0]) * scale, 16 * scale)
        });
        u32::try_from(numerator / denominator).unwrap()
    }

    fn report_bytes(&self, at: Duration, clock_rate: u32, expected_reporter: u32) -> Vec<u8> {
        fn span(sequences: &BTreeSet<u64>) -> u64 {
            sequences
                .first()
                .zip(sequences.last())
                .map_or(0, |(&first, &last)| last - first + 1)
        }

        let prior = self.sequences(self.reported);
        let all = self.sequences(self.arrivals.len());
        let total_expected = span(&all);
        let interval_expected = total_expected - span(&prior);
        let interval_received = u64::try_from(all.difference(&prior).count()).unwrap();
        let interval_lost = i128::from(interval_expected) - i128::from(interval_received);
        let fraction_lost = if interval_lost > 0 {
            u8::try_from(256 * interval_lost / i128::from(interval_expected)).unwrap()
        } else {
            0
        };
        let (stamp, delay) = self.sender_report.map_or((0, 0), |(ntp, arrival)| {
            let elapsed = at - arrival;
            let delay = elapsed.as_secs() * 65_536
                + u64::from(elapsed.subsec_nanos()) * 65_536 / 1_000_000_000;
            ((ntp >> 16) as u32, u32::try_from(delay).unwrap())
        });
        let cumulative_lost =
            i32::try_from(total_expected).unwrap() - i32::try_from(all.len()).unwrap();
        let mut expected = vec![0x81, 201, 0, 7];
        expected.extend_from_slice(&expected_reporter.to_be_bytes());
        expected.extend_from_slice(&REMOTE_SOURCE.to_be_bytes());
        let [_, high, mid, low] = cumulative_lost.to_be_bytes();
        expected.extend_from_slice(&[fraction_lost, high, mid, low]);
        for field in [
            u32::try_from(*all.last().unwrap()).unwrap(),
            self.jitter(clock_rate),
            stamp,
            delay,
        ] {
            expected.extend_from_slice(&field.to_be_bytes());
        }
        expected
    }
}

struct Scenario {
    stream: ReceiveStream,
    ledger: Ledger,
    start: Instant,
    clock_rate: u32,
}

impl Scenario {
    fn packet(&mut self, ms: u64, sequence: u64, timestamp: u64, repair: bool) {
        let at = Duration::from_millis(ms);
        let accepted =
            self.stream
                .accept(sequence as u16, timestamp as u32, self.start + at, repair);
        // The trace stays within the legal reorder window. Duplicate identity is the
        // explicit primary sequence, independent of the receiver's unwrapping and ring.
        assert_eq!(
            accepted,
            (!self
                .ledger
                .arrivals
                .iter()
                .any(|packet| packet.sequence == sequence))
            .then_some(sequence),
            "acceptance at {ms} ms for {sequence}"
        );
        self.ledger.arrivals.push(Arrival {
            sequence,
            timestamp,
            at,
            repair,
        });
    }

    fn sender_report(&mut self, ms: u64, ntp: u64) {
        let at = Duration::from_millis(ms);
        self.stream
            .sender_report((ntp >> 32) as u32, ntp as u32, self.start + at);
        self.ledger.sender_report = Some((ntp, at));
    }

    fn report(&mut self, ms: u64) {
        let at = Duration::from_millis(ms);
        let now = self.start + at;
        let actual = self
            .stream
            .poll_control(now, LOCAL_REPORTER, REMOTE_SOURCE)
            .unwrap();
        assert_eq!(
            actual,
            self.ledger
                .report_bytes(at, self.clock_rate, LOCAL_REPORTER),
            "report at {at:?}, {} Hz",
            self.clock_rate
        );
        // Same valid local bytes, same oracle, only the expected reporter is wrong.
        assert_ne!(
            actual,
            self.ledger.report_bytes(at, self.clock_rate, REMOTE_SOURCE)
        );
        self.ledger.reported = self.ledger.arrivals.len();
        assert!(
            self.stream
                .poll_control(now, LOCAL_REPORTER, REMOTE_SOURCE)
                .is_none()
        );
    }
}

#[test]
fn report_matches_the_receiver_event_ledger() {
    for clock_rate in [48_000, 90_000] {
        let start = Instant::now();
        let mut s = Scenario {
            stream: ReceiveStream::new(clock_rate, false),
            ledger: Ledger::default(),
            start,
            clock_rate,
        };
        assert!(s.stream.take_report(start).is_none());
        let timestamp = (1_u64 << 32) - 1_000;
        s.packet(0, 65_533, timestamp, false);
        s.packet(80, 65_537, timestamp + 6_688, false); // sequence and RTP timestamp wrap
        s.packet(90, 65_536, timestamp + 500, false); // reorder into the gap
        s.packet(95, 65_537, timestamp + 6_688, false); // duplicate forward original
        assert!(
            s.stream
                .take_report(start + Duration::from_millis(999))
                .is_none()
        );
        s.report(1_000); // two packets still missing; no SR yet

        s.sender_report(1_300, 0xffff_ffff_c123_4567);
        s.report(2_000); // quiet interval, unchanged cumulative loss and jitter

        s.sender_report(2_100, 0x0000_0000_4123_4567); // NTP era and compact LSR wrap
        s.packet(2_200, 65_535, timestamp + 250, true); // late RTX closes part of the gap
        s.packet(2_210, 65_535, timestamp + 250, false); // duplicate across RTX/original
        s.report(3_000); // one receipt, nothing newly expected

        s.packet(3_100, 65_534, timestamp + 125, false);
        s.packet(3_110, 65_532, timestamp - 250, false); // reorder below the first sequence
        s.report(4_000); // more receipts than expected, no cumulative loss

        s.packet(4_120, 65_540, timestamp + 370_544, false);
        s.report(5_000); // fractional loss and a second nonzero jitter update
    }
}

#[test]
fn loss_projection_respects_signed_and_scaled_field_limits() {
    for (expected, received, cumulative_lost, fraction_lost) in [
        (0, 0, 0, 0),
        (0, 1, -1, 0),
        (1, 0, 1, 255),
        (0x7f_fffe, 0, 0x7f_fffe, 255),
        (0x7f_ffff, 0, 0x7f_ffff, 255),
        (0x80_0000, 0, 0x7f_ffff, 255),
        (1, 0x80_0000, -0x7f_ffff, 0),
        (1, 0x80_0001, -0x80_0000, 0),
        (1, 0x80_0002, -0x80_0000, 0),
        (u64::MAX, u64::MAX / 2, 0x7f_ffff, 128),
    ] {
        let counts = ReceptionCounts { expected, received };
        assert_eq!(counts.cumulative_lost(), cumulative_lost, "{counts:?}");
        assert_eq!(counts.fraction_lost(), fraction_lost, "{counts:?}");
    }
}

#[test]
fn extended_sequence_projects_to_wire_width_and_checks_internal_bounds() {
    let start = Instant::now();
    let mut stream = ReceiveStream::new(90_000, false);
    assert_eq!(stream.accept(0, 0, start, false), Some(0));
    assert_eq!(stream.accept(u16::MAX, 0, start, false), None); // checked underflow
    assert_eq!(stream.received(), 1);

    // Start near the counter limits without replaying billions of packets.
    let mut stream = ReceiveStream::new(90_000, false);
    let near_wrap = u64::from(u32::MAX) - 1;
    stream.base = Some(near_wrap);
    stream.receipts.record(near_wrap);
    stream.received = 1;
    assert_eq!(
        stream.accept(u16::MAX, 0, start, false),
        Some(near_wrap + 1)
    );
    let before = stream.take_report(start + Duration::from_secs(1)).unwrap();
    assert_eq!(before.highest_sequence, u32::MAX);
    assert_eq!(
        before.interval,
        ReceptionCounts {
            expected: 2,
            received: 2
        }
    );
    assert_eq!(
        stream.accept(0, 0, start + Duration::from_secs(1), false),
        Some(near_wrap + 2)
    );
    let after = stream.take_report(start + Duration::from_secs(2)).unwrap();
    assert_eq!(after.highest_sequence, 0);
    assert_eq!(
        after.interval,
        ReceptionCounts {
            expected: 1,
            received: 1
        }
    );

    let mut stream = ReceiveStream::new(90_000, false);
    stream.base = Some(u64::MAX - 1);
    stream.receipts.record(u64::MAX - 1);
    assert_eq!(stream.accept(0, 0, start, false), None); // checked overflow
    assert_eq!(stream.receipts.highest(), Some(u64::MAX - 1));
    assert_eq!(stream.received(), 0);
}

#[test]
fn sr_delay_rounds_down_in_compact_ntp_units_and_clamps() {
    let start = Instant::now();
    for (age, ticks) in [
        (Duration::from_nanos(15_258), 0),
        (Duration::from_nanos(15_259), 1),
        (Duration::new(65_535, 999_984_741), u32::MAX - 1),
        (Duration::new(65_535, 999_984_742), u32::MAX),
        (Duration::from_secs(65_536), u32::MAX),
    ] {
        let now = start + age.max(Duration::from_secs(1));
        let mut stream = ReceiveStream::new(90_000, false);
        assert_eq!(stream.accept(1, 0, start, false), Some(1));
        stream.sender_report(1, 0, now - age);
        let report = stream.take_report(now).unwrap();
        assert_eq!(report.delay_since_last_sender_report, ticks, "age {age:?}");
    }
}

#[test]
fn jitter_projection_clamps_instead_of_wrapping() {
    let start = Instant::now();
    let limit = u64::from(u32::MAX) * 16;
    for (q4, ticks) in [
        (limit - 1, u32::MAX - 1),
        (limit, u32::MAX),
        (limit + 16, u32::MAX),
    ] {
        let mut stream = ReceiveStream::new(90_000, false);
        assert_eq!(stream.accept(1, 0, start, false), Some(1));
        stream.jitter_q4 = q4;
        let report = stream.take_report(start + Duration::from_secs(1)).unwrap();
        assert_eq!(report.jitter, ticks, "Q4 jitter {q4}");
    }
}
