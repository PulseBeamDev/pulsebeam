"""Write an interactive timeline from pulsebeam bench CSVs."""

import argparse
from html import escape
import re

from plotly.subplots import make_subplots

from bench_csv import timeline


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--latency-csv", required=True)
    parser.add_argument("--snapshots-csv", required=True)
    parser.add_argument("--label", required=True)
    parser.add_argument("--window", type=float, default=1.0)
    parser.add_argument("--offset-ms", type=float, default=0)
    parser.add_argument("--duration-ms", type=float)
    parser.add_argument("--metric", choices=["delay_us", "rtt_us"], default="delay_us")
    parser.add_argument("--output")
    args = parser.parse_args()
    data = timeline(args.latency_csv, args.snapshots_csv, args.window,
                    args.metric, args.offset_ms, args.duration_ms)
    metric = "Delay" if args.metric == "delay_us" else "RTT"
    panels = [
        (f"{metric} (ms)", {"p50": "P50", "p9999": "P99.99", "max_ms": "Max"}),
        ("Measured Mbps", {"rx": "RX", "tx": "TX", "total": "Total"}),
        ("Loss (%)", {"loss_pct": "Mean reported loss"}),
        ("Agents", {"agents": "Observed agents"}),
    ]
    fig = make_subplots(rows=len(panels), shared_xaxes=True)
    for row, (unit, columns) in enumerate(panels, 1):
        for key, label in columns.items():
            if data[key].notna().any():
                fig.add_scatter(x=data.index, y=data[key], name=label, mode="lines+markers",
                                row=row, col=1)
        if data[list(columns)].isna().all().all():
            fig.add_annotation(text="No measurements", showarrow=False,
                               x=0.5, y=0.5, xref="x domain", yref="y domain", row=row, col=1)
        fig.update_yaxes(title_text=unit, row=row, col=1)
    fig.update_xaxes(title_text=f"Seconds since {args.offset_ms:g} ms", row=len(panels), col=1)
    fig.update_layout(title=f"{escape(args.label)}: {args.window:g} s windows", height=900,
                      hovermode="x unified", template="plotly_white")
    label = re.sub(r"[^a-zA-Z0-9_-]", "_", args.label)
    output = args.output or f"benchmark_{label}.html"
    fig.write_html(output, include_plotlyjs="cdn")
    print(output)


if __name__ == "__main__":
    main()
