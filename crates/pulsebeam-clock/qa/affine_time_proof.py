"""Finite exact-arithmetic contract for the shipped local clock conversions."""

from fractions import Fraction
from itertools import product
from math import ceil, floor
import hashlib
import os
from pathlib import Path
import random
import subprocess
import sys

from proof_receipt import proof_identity, require, write_receipt
from proof_resources import measure, measure_self


OWNER = "//crates/pulsebeam-clock:affine_time_proof"
PROBE = "domain::timeline::affine_time_tests::proof_probe"
SEED = 0xAFF1_1E
PPM = 1_000_000
I64 = range(-(2**63), 2**63)
I128 = range(-(2**127), 2**127)
PROPERTIES = (
    "signed affine floor and Euclidean residue, including wide products and checked overflow",
    "exact slew crossing and ties preserve the sealed RTP frontier",
    "sender report drift and measurement intervals intersect at exact rational edges",
    "reject truncate-negative-half-tie and floor-report-drift-edge",
)


class ConversionError(Exception):
    pass


def checked(value, bounds):
    if value not in bounds:
        raise ConversionError("Overflow")
    return value


def wide_line(x0, y0, units, per, x):
    delta = checked(x - x0, I128)
    q = checked(floor(Fraction(delta * units, per)), I128)
    return checked(y0 + q, I128)


def exact_result(op, a):
    if op == "scale":
        delta, units, per = a
        if min(units, per) <= 0:
            raise ConversionError("Invalid")
        exact = Fraction(delta * units, per)
        q = checked(floor(exact), I128)
        return q, int((exact - q) * per)
    if op == "line":
        return checked(wide_line(*a), I64),
    if op == "slew":
        x0, y0, units, per, start, previous, ppm, x = a
        slope = Fraction(units, per)
        target = y0 + (x - x0) * slope
        at_start = y0 + (start - x0) * slope
        if previous == floor(at_start):
            return floor(target), "none"
        relative_rate = slope * Fraction(ppm, PPM)
        increasing = previous < at_start
        corrected = previous + (x - start) * (slope + (relative_rate if increasing else -relative_rate))
        crossing = abs(previous - at_start) / relative_rate
        choose = min if increasing else max
        return floor(choose(target, corrected)), ceil(crossing)
    if op == "reports":
        rate, ticks, elapsed, first, second, ppm = a
        # From the first report's interval, propagate both extreme slopes.
        duration = Fraction(ticks * 10**9, rate)
        drift = duration * Fraction(ppm, PPM)
        low = max(duration - drift - first, elapsed - second)
        high = min(duration + drift + first, elapsed + second)
        if low > high:
            raise ConversionError("OutOfWindow")
        scale = rate * PPM
        return low * scale, high * scale
    raise ValueError(op)


def exact(op, operands):
    try:
        return " ".join(map(str, exact_result(op, operands)))
    except ConversionError as error:
        return str(error)


def grid():
    delta = (I128.start, I128.start + 1, -(2**126), -(2**64), *range(-5, 6), 2**64, 2**126, I128.stop - 2, I128.stop - 1)
    ratios = (-1, 0, 1, 2, 3, 5, PPM, 10**9, 2**64, I128.stop - 2, I128.stop - 1)
    rng = random.Random(SEED)
    yield from (("scale", a) for a in product(delta, ratios, ratios))
    for _ in range(512):
        yield "scale", (rng.randrange(I128.start, I128.stop), rng.randrange(1, I128.stop), rng.randrange(1, I128.stop))
    for x0, y0, units, per, x in product((I128.start, -1, 1, I128.stop - 1),
                                         (I64.start, -1, 1, I64.stop - 1), (1, 3), (1, 2), delta):
        yield "line", (x0, y0, units, per, x)
    for slope, previous, ppm, x in product(((1, 3), (1, 2), (3, 2), (4, 1)), range(-2, 5),
                                            (1, 10_000, 100_000), (1, 2, 3, 9, 10, 11, 29, 30, 31, 32, 10**7)):
        yield "slew", (0, 0, *slope, 1, previous, ppm, x)
    for rate, ticks, ppm, first, second in product(
            (1, 8000, 44100, 48000, 90000, 10**9, 2**32 - 1), (1, 7, 4800, 2**32),
            (1, 1000, 200000), (0, 1, 75000), (0, 1, 100000)):
        duration = Fraction(ticks * 10**9, rate)
        drift = duration * Fraction(ppm, PPM)
        for edge in (duration - drift - first - second, duration + drift + first + second):
            for elapsed in range(floor(edge) - 1, floor(edge) + 3):
                yield "reports", (rate, ticks, elapsed, first, second, ppm)


def probe(binary, cases):
    cmd = [str(binary.resolve()), "--exact", "--ignored", PROBE]
    listing = subprocess.check_output([*cmd, "--list", "--format", "terse"], text=True)
    require(listing.strip() == f"{PROBE}: test", f"missing exact clock probe: {listing!r}")
    inputs = "".join(f"{op} {' '.join(map(str, operands))}\n" for _, op, operands, _ in cases)
    result = measure([*cmd, "--nocapture"], "shipped-probe", input=inputs, timeout=None)
    require(result.returncode == 0, f"shipped clock probe failed: {result.stdout[-1000:]}\n{result.stderr}")
    observed = [row.split(maxsplit=2)[1:] for row in result.stdout.splitlines() if row.startswith("affine-result ")]
    require(len(observed) == len(cases), f"clock probe returned {len(observed)} of {len(cases)} cases")
    for index, (label, output) in enumerate(observed):
        require(int(label) == index, f"clock probe returned case {label}, expected {index}")
        yield output


def calibrate(named):
    # Two deliberately false contracts. Require the exact named witnesses, not a probe error.
    a, output = named["scale_neg_half"]
    truncated = int(Fraction(a[0] * a[1], a[2]))
    negative = "truncate-negative-half-tie"
    require(truncated == 0 and output == "-1 1", f"negative calibration did not reject {negative}")
    print(f"rejected {negative}: scale_neg_half floors to {output}, not {truncated}")
    a, output = named["reports_fractional_lower"]
    negative = "floor-report-drift-edge"
    rate, ticks, elapsed, first, second, ppm = a
    lower = Fraction(ticks * 10**9 * (PPM - ppm), rate * PPM) - first
    require(floor(lower) == elapsed + second < lower and output == "OutOfWindow",
            f"negative calibration did not reject {negative}")
    print(f"rejected {negative}: report {elapsed} precedes exact lower bound {lower}")


def main(binary, *source_names):
    sources = {p: hashlib.sha256(Path(p).read_bytes()).hexdigest() for p in source_names}
    fixture, = (Path(p) for p in sources if p.endswith("/affine_time.vectors"))
    cases = []
    for row in fixture.read_text().splitlines():
        if row and not row.startswith("#"):
            case, boundary = row.split(" | ")
            name, op, *operands = case.split()
            cases.append((name, op, tuple(map(int, operands)), boundary))
    cases.extend((None, op, a, None) for op, a in grid())

    report_cases = 0
    named = {}
    for (name, op, a, boundary), actual in zip(cases, probe(binary, cases), strict=True):
        expected = exact(op, a)
        require(actual == expected, f"{name or op} {a}: shipped={actual}, rational={expected}")
        if name is not None:
            require(name not in named and boundary == expected, f"stale or duplicate exact vector {name}: {boundary}")
            named[name] = (a, actual)
        report_cases += op == "reports"
    calibrate(named)
    print(f"checked {len(cases)} local conversions ({len(named)} exact vectors) including {report_cases} report intersections")

    py = ".".join(map(str, sys.version_info[:3]))
    identity = proof_identity(owner=OWNER, engine="rational", sources=sources,
                              features=("finite-grid-v1", f"seed={SEED:#x}"),
                              tools={"python-fractions": py}, properties=PROPERTIES)
    write_receipt(Path(os.environ["TEST_UNDECLARED_OUTPUTS_DIR"]), identity,
                  domain="finite signed-width, exact-boundary and seeded grids; two-report intervals",
                  trust=("Bazel builds the owner unit probe from the production Rust module tree",
                         "Python Fraction is the unbounded rational oracle, not a universal machine proof",
                         "report feasibility assumes the supplied drift and measurement error bounds; no host synchronization claim"),
                  cost={"cases": len(cases), "report_intersections": report_cases, "negative_calibrations": 2})


if __name__ == "__main__":
    with measure_self("rational-grid"):
        main(Path(sys.argv[1]), *sys.argv[2:])
