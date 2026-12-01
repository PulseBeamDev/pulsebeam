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
U64 = range(2**64)
PROPERTIES = (
    "signed affine floor and Euclidean residue, including wide products and checked overflow",
    "latest inverse on plateaux, residual in gaps, exact slew crossing and ties",
    "exchange, source-to-local and RTP error intervals enclose their stated input errors",
    "reject truncate-negative-half-tie and floor-source-drift-underbounds",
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
    if op == "inverse":
        x0, y0, units, per, target, _ = a
        if not wide_line(x0, y0, units, per, I64.start) <= target <= wide_line(x0, y0, units, per, I64.stop - 1):
            raise ConversionError("Unresolved")
        slope = Fraction(units, per)
        # floor(line(x)) <= target iff line(x) < target + 1, strictly.
        upper = x0 + (target + 1 - y0) / slope
        x = min(ceil(upper) - 1, I64.stop - 1)
        return x, checked(target - floor(y0 + (x - x0) * slope), I64)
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
    if op == "exchange":
        received, rtt, asymmetry, error = a
        center = checked(floor(received - Fraction(rtt, 2)), I64)
        return center, checked(error + ceil(Fraction(asymmetry, 2)) + rtt % 2, U64)
    if op == "radius":
        x0, y0, x, y, age, source_error, anchor_error, ppm = a
        d = Fraction(ppm, PPM)
        radius = abs(y0 + x - x0 - y) + anchor_error + ceil(max(age, abs(x - x0)) * d)
        return checked(radius + source_error + ceil(source_error * d), U64),
    if op == "report":
        x0, y0, rate, x, assigned, anchor_error, ppm = a
        period = Fraction(10**9, rate)
        n = checked(floor(y0 + (x - x0) * period), I64)
        phase = ceil(period)
        drift = ceil(Fraction(ppm, PPM) * (abs(n - y0) + phase))
        return checked(abs(assigned - n) + anchor_error + phase + drift + 2, U64),
    raise ValueError(op)


def exact(op, operands):
    try:
        return " ".join(map(str, exact_result(op, operands)))
    except ConversionError as error:
        return str(error)


def physical_endpoints(op, a):
    # Each truth model is affine in each input error with the others fixed.
    # The corners therefore bound the entire input-error box, not just samples.
    signs = (-1, 1)
    if op == "exchange":
        received, rtt, asymmetry, error = a
        return [received - Fraction(rtt + s * asymmetry, 2) + e * error for s, e in product(signs, repeat=2)]
    if op == "radius":
        x0, y0, x, _, _, source_error, anchor_error, ppm = a
        return [y0 + e * anchor_error + (x + p * source_error - x0) * (1 + k * Fraction(ppm, PPM))
                for e, p, k in product(signs, repeat=3)]
    if op == "report":
        x0, y0, rate, x, _, anchor_error, ppm = a
        return [y0 + e * anchor_error + (x + p - x0) * Fraction(10**9, rate) * (1 + k * Fraction(ppm, PPM))
                for e, p, k in product(signs, repeat=3)]
    return []


def encloses(center, radius, endpoints):
    return all(center - radius <= edge <= center + radius for edge in endpoints)


def verify_enclosure(op, a, output):
    if output == "Overflow":
        return 0
    endpoints = physical_endpoints(op, a)
    if not endpoints:
        return 0
    values = tuple(map(int, output.split()))
    if op == "exchange":
        center, radius = values
    else:
        center, radius = a[3 if op == "radius" else 4], values[0]
    require(encloses(center, radius, endpoints), f"under-enclosed {op} {a}: {output} versus {endpoints}")
    return len(endpoints)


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
    for x0, y0, slope, target, installed in product((-2, 0, 3), (-2, 0, 3),
                                                     ((1, 3), (2, 3), (1, 1), (3, 2), (7, 1)),
                                                     (I64.start, *range(-4, 5), I64.stop - 1), (0, 1)):
        yield "inverse", (x0, y0, *slope, target, installed)
    for slope, previous, ppm, x in product(((1, 3), (1, 2), (3, 2), (4, 1)), range(-2, 5),
                                            (1, 10_000, 100_000), (1, 2, 3, 9, 10, 11, 29, 30, 31, 32, 10**7)):
        yield "slew", (0, 0, *slope, 1, previous, ppm, x)
    for received, rtt, error in product((I64.start, I64.start + 4, -3, 0, I64.stop - 1), range(1, 9), (0, 1, 5, U64.stop - 1)):
        for asymmetry in range(rtt + 1):
            yield "exchange", (received, rtt, asymmetry, error)
    for x, assigned, age, source_error, anchor_error, ppm in product(
            (-1001, -1, 0, 1, 1001), (-2, 0, 2), (0, 1, 1001), (0, 1, 3), (0, 1), (1, 1_000, 200_000)):
        yield "radius", (0, 0, x, assigned, age, source_error, anchor_error, ppm)
    for rate, x, assigned, error, ppm in product((1, 8_000, 44_100, 90_000, 10**9, 2 * 10**9, 2**32 - 1),
                                                  range(-5, 6), (-1, 0, 1), (0, 1), (1, 1_000, 200_000)):
        yield "report", (0, 0, rate, x, assigned, error, ppm)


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
    a, output = named["radius_fractional_source_drift"]
    negative = "floor-source-drift-underbounds"
    floored = a[5] + floor(a[5] * Fraction(a[7], PPM))
    endpoints = physical_endpoints("radius", a)
    require(int(output) == 2 and not encloses(a[3], floored, endpoints), f"negative calibration did not reject {negative}")
    print(f"rejected {negative}: radius {floored} misses exact endpoints {min(endpoints)} and {max(endpoints)}")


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

    corners = 0
    named = {}
    for (name, op, a, boundary), actual in zip(cases, probe(binary, cases), strict=True):
        expected = exact(op, a)
        require(actual == expected, f"{name or op} {a}: shipped={actual}, rational={expected}")
        if name is not None:
            require(name not in named and boundary == expected, f"stale or duplicate exact vector {name}: {boundary}")
            named[name] = (a, actual)
        corners += verify_enclosure(op, a, actual)
    calibrate(named)
    print(f"checked {len(cases)} local conversions ({len(named)} exact vectors) and {corners} rational interval endpoints")

    py = ".".join(map(str, sys.version_info[:3]))
    identity = proof_identity(owner=OWNER, engine="rational", sources=sources,
                              features=("finite-grid-v1", f"seed={SEED:#x}"),
                              tools={"python-fractions": py}, properties=PROPERTIES)
    write_receipt(Path(os.environ["TEST_UNDECLARED_OUTPUTS_DIR"]), identity,
                  domain="finite signed-width, exact-boundary and seeded grids; no calibration lifecycle",
                  trust=("Bazel builds the owner unit probe from the production Rust module tree",
                         "Python Fraction is the unbounded rational oracle, not a universal machine proof",
                         "enclosure assumes the stated reference, path asymmetry, anchor, source, tick phase and rate bounds; no host synchronization claim"),
                  cost={"cases": len(cases), "interval_endpoints": corners, "negative_calibrations": 2})


if __name__ == "__main__":
    with measure_self("rational-grid"):
        main(Path(sys.argv[1]), *sys.argv[2:])
