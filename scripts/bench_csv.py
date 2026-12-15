"""Window the observations written by pulsebeam bench."""

import math

import pandas as pd


AGENT = ["room_id", "agent_id"]
KEYS = ["elapsed_ms", *AGENT]


def read(path, *metrics):
    columns = [*KEYS, *metrics]
    types = {name: "float64" if name == "loss_pct" else "UInt64" for name in columns}
    data = pd.read_csv(path, dtype=types, keep_default_na=False, na_values=[""])
    if list(data) != columns or data[KEYS].isna().any().any():
        raise ValueError(f"{path}: expected {','.join(columns)} with complete timestamps and IDs")
    return data


def throughput(snapshots, start, end, width):
    # Prorate measured bytes by interval overlap. Never difference totals across
    # clients joining, leaving or resetting counters.
    rates = {}
    previous = {}
    for row in snapshots.sort_values("elapsed_ms", kind="stable").itertuples(index=False):
        agent = row.room_id, row.agent_id
        prior = previous.get(agent)
        previous[agent] = row
        if prior is None:
            continue
        a, b = int(prior.elapsed_ms), int(row.elapsed_ms)
        left, right = max(a, start), min(b, end)
        if left >= right:
            continue
        for direction in ("tx_bytes", "rx_bytes"):
            first, last = getattr(prior, direction), getattr(row, direction)
            if pd.isna(first) or pd.isna(last) or last < first:
                continue
            mbps = (int(last) - int(first)) * 0.008 / (b - a)
            for i in range(math.floor((left - start) / width), math.ceil((right - start) / width)):
                lo = start + i * width
                hi = min(lo + width, end)
                overlap = min(hi, right) - max(lo, left)
                if overlap > 0:
                    bucket = rates.setdefault(i, {})
                    bucket[direction] = bucket.get(direction, 0) + mbps * overlap / (hi - lo)
    return pd.DataFrame.from_dict(rates, orient="index", columns=["tx_bytes", "rx_bytes"], dtype=float)


def timeline(latency, snapshots, seconds, metric="delay_us", offset_ms=0, duration_ms=None):
    width = seconds * 1000
    if not math.isfinite(width) or width <= 0 or not math.isfinite(offset_ms) or offset_ms < 0:
        raise ValueError("expected a positive window and a nonnegative offset")
    if duration_ms is not None and (not math.isfinite(duration_ms) or duration_ms <= 0):
        raise ValueError("expected a positive duration")
    delays = read(latency, "delay_us")
    counters = read(snapshots, "tx_bytes", "rx_bytes", "rtt_us", "loss_pct")
    last = max((int(d.elapsed_ms.max()) for d in (delays, counters) if not d.empty), default=-1)
    end = min(last, offset_ms + duration_ms) if duration_ms is not None else last
    if end < offset_ms:
        raise ValueError("no observations in range")
    bins = pd.DataFrame(index=range(math.floor((end - offset_ms) / width) + 1))
    for data in (delays, counters):
        data["bin"] = ((data.elapsed_ms.astype(float) - offset_ms) // width).astype(int)
    selected = [d[d.elapsed_ms.between(offset_ms, end)] for d in (delays, counters)]
    observed = pd.concat([d[["bin", *AGENT]] for d in selected]).drop_duplicates()
    bins["agents"] = observed.groupby("bin").size()
    bins["loss_pct"] = selected[1].groupby("bin").loss_pct.mean()
    bins[["tx", "rx"]] = throughput(counters, offset_ms, end, width)
    bins["total"] = bins.tx + bins.rx

    values = selected[0 if metric == "delay_us" else 1].dropna(subset=[metric]).copy()
    values["ms"] = values[metric].astype(float) / 1000
    samples = values.groupby("bin").ms
    bins["p50"] = samples.median()
    bins["p9999"] = samples.quantile(0.9999)
    bins["max_ms"] = samples.max()
    tails = values.groupby(["bin", *AGENT]).ms.quantile(0.999).groupby(level="bin")
    bins["worst_tail"] = tails.max()
    bins["median_tail"] = tails.median()
    bins.index = bins.index * seconds
    return bins
