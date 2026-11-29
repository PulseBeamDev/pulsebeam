use std::io::{self, BufRead};
use std::str::{FromStr, SplitWhitespace};

use super::{Line, Point, Segment, Timeline};
use crate::domain::affine::{
    affine_scale, exchange_center, global_uncertainty, report_uncertainty,
};
use crate::domain::{
    ActiveExchange, ClockDomain, DataCapture, DataReceipt, LocalOrigin, ReferenceQuality,
    ReferenceSample, RtpSample,
};
use crate::domain_tests::CONFIG;
use crate::time::{
    Binding, ClockRate, DomainId, Generation, GlobalInstant, MonotonicTime, NS_PER_SECOND,
    SourceTime,
};

const VECTORS: &str = include_str!("affine_time.vectors");

fn vectors() -> impl Iterator<Item = (&'static str, &'static str, &'static str)> {
    VECTORS
        .lines()
        .filter(|row| !row.is_empty() && !row.starts_with('#'))
        .map(|row| {
            let (case, expected) = row.split_once(" | ").unwrap();
            let (name, input) = case.split_once(' ').unwrap();
            (name, input, expected)
        })
}

fn number<T: FromStr>(words: &mut SplitWhitespace<'_>) -> T {
    words.next().unwrap().parse().ok().unwrap()
}

fn point(words: &mut SplitWhitespace<'_>) -> Point {
    Point {
        x: number(words),
        y: number(words),
    }
}

fn line(words: &mut SplitWhitespace<'_>) -> Line {
    Line {
        origin: point(words),
        units: number(words),
        per: number(words),
    }
}

fn run(input: &str) -> String {
    let mut words = input.split_whitespace();
    let result = match words.next().unwrap() {
        "scale" => affine_scale(number(&mut words), number(&mut words), number(&mut words))
            .map(|(floor, residue)| format!("{floor} {residue}")),
        "line" => line(&mut words)
            .at(number(&mut words))
            .map(|value| value.to_string()),
        "inverse" => {
            let target = line(&mut words);
            let global = number(&mut words);
            let mut timeline = Timeline::new(2);
            if number::<u8>(&mut words) == 1 {
                timeline.start(target);
            }
            timeline
                .source_at_global(global, target)
                .map(|(source, residual)| format!("{source} {residual}"))
        }
        "slew" => {
            let target = line(&mut words);
            let frontier = number(&mut words);
            let previous = number(&mut words);
            let ppm = number(&mut words);
            let x = number(&mut words);
            Segment::build(target, frontier, previous, ppm).and_then(|segment| {
                let (value, _) = segment.at(x)?;
                let crossing = segment
                    .correction
                    .map_or_else(|| "none".into(), |c| c.finished_after.to_string());
                Ok(format!("{value} {crossing}"))
            })
        }
        "exchange" => exchange_center(
            number(&mut words),
            number(&mut words),
            number(&mut words),
            number(&mut words),
        )
        .map(|(center, radius)| format!("{center} {radius}")),
        "radius" => global_uncertainty(
            point(&mut words),
            point(&mut words),
            number(&mut words),
            number(&mut words),
            number(&mut words),
            number(&mut words),
        )
        .map(|radius| radius.to_string()),
        "report" => {
            let nominal = Line {
                origin: point(&mut words),
                units: NS_PER_SECOND,
                per: i128::from(number::<u32>(&mut words)),
            };
            report_uncertainty(
                nominal,
                number(&mut words),
                number(&mut words),
                number(&mut words),
                number(&mut words),
            )
            .map(|radius| radius.to_string())
        }
        _ => panic!("unknown affine operation: {input}"),
    };
    assert!(words.next().is_none(), "unexpected operand: {input}");
    result.unwrap_or_else(|error| format!("{error:?}"))
}

#[test]
fn exact_boundaries() {
    for (name, input, expected) in vectors() {
        assert_eq!(run(input), expected, "{name}: {input}");
    }
}

#[test]
#[ignore = "input and oracle are supplied by the affine_time_proof target"]
fn proof_probe() {
    for (index, input) in io::stdin().lock().lines().enumerate() {
        let result = run(&input.unwrap());
        println!("affine-result {index} {result}");
    }
}

fn clock(origin: i64) -> ClockDomain {
    ClockDomain::new(
        CONFIG,
        Binding {
            domain: DomainId(1),
            generation: Generation(1),
        },
        LocalOrigin {
            at: MonotonicTime::from_nanos(0),
            global: GlobalInstant::from_nanos(origin),
        },
    )
    .unwrap()
}

#[test]
fn clock_paths_reuse_exact_boundaries() {
    let (mut rtp, mut exchange) = (false, false);
    for (name, input, expected) in vectors() {
        let mut words = input.split_whitespace();
        if name.starts_with("clock_rtp_") {
            assert_eq!(words.next(), Some("line"));
            let nominal = line(&mut words);
            assert_eq!(nominal.units, NS_PER_SECOND);
            let origin = nominal
                .origin
                .y
                .checked_add(i64::try_from(CONFIG.nominal_delay_ns).unwrap())
                .unwrap();
            let mut clock = clock(origin);
            let rate = ClockRate::new(u32::try_from(nominal.per).unwrap()).unwrap();
            let binding = clock.bind_track(0, rate).unwrap();
            let now = MonotonicTime::from_nanos(0);
            clock
                .bootstrap_track(
                    RtpSample {
                        binding,
                        tick: nominal.origin.x,
                    },
                    now,
                    now,
                )
                .unwrap();
            let sample = RtpSample {
                binding,
                tick: number(&mut words),
            };
            let projected = clock.project_rtp(sample, now).unwrap();
            assert_eq!(projected.global.as_nanos().to_string(), expected, "{name}");
            rtp = true;
        } else if name == "clock_exchange_odd_tie" {
            assert_eq!(words.next(), Some("exchange"));
            let received = number(&mut words);
            let rtt = number(&mut words);
            let asymmetry = number(&mut words);
            let reference_error = number(&mut words);
            let mut clock = clock(received);
            let now = MonotonicTime::from_nanos(rtt);
            let binding = clock.binding();
            let source = SourceTime::from_nanos(0);
            clock
                .observe_exchange(
                    ActiveExchange {
                        binding,
                        source,
                        sent_at: MonotonicTime::from_nanos(0),
                        reference: ReferenceSample {
                            at: now,
                            global: GlobalInstant::from_nanos(received),
                            quality: ReferenceQuality::Qualified {
                                uncertainty_ns: reference_error,
                            },
                        },
                        asymmetry_bound_ns: Some(asymmetry),
                    },
                    source,
                    now,
                )
                .unwrap();
            let projected = clock
                .project_data(
                    Some(DataCapture {
                        binding,
                        source,
                        uncertainty_ns: 0,
                    }),
                    DataReceipt {
                        at: now,
                        latest_global: Some(GlobalInstant::from_nanos(received)),
                    },
                    now,
                )
                .unwrap();
            assert_eq!(
                format!(
                    "{} {}",
                    projected.global.as_nanos(),
                    projected.absolute_uncertainty_ns.unwrap()
                ),
                expected,
                "{name}"
            );
            exchange = true;
        }
    }
    assert!(rtp && exchange);
}
