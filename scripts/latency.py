"""Plot per-agent delay tails and measured traffic over time."""

import argparse

import matplotlib.pyplot as plt

from bench_csv import timeline


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--latency-csv", default="latency.csv")
    parser.add_argument("--snapshots-csv", default="snapshots.csv")
    parser.add_argument("--window-secs", type=float, default=5)
    args = parser.parse_args()
    data = timeline(args.latency_csv, args.snapshots_csv, args.window_secs)
    fig, (tail, traffic, agents) = plt.subplots(3, sharex=True, figsize=(12, 8), layout="constrained")
    fig.suptitle(f"PulseBeam bench: {args.window_secs:g} s windows")
    for axis, columns, unit in (
        (tail, {"worst_tail": "Worst agent", "median_tail": "Median agent"}, "Agent P99.9 delay (ms)"),
        (traffic, {"total": "Total", "tx": "TX", "rx": "RX"}, "Measured Mbps"),
        (agents, {"agents": "Observed agents"}, "Agents"),
    ):
        for name, label in columns.items():
            if data[name].notna().any():
                axis.plot(data.index, data[name], ".-", label=label)
        if axis.lines:
            axis.legend()
        else:
            axis.text(0.5, 0.5, "No measurements", ha="center", transform=axis.transAxes)
        axis.set_ylabel(unit)
        axis.grid(alpha=0.2)
    agents.set_xlabel("Elapsed seconds")
    fig.savefig("pulsebeam_scalability.png", dpi=300)
    plt.show()


if __name__ == "__main__":
    main()
