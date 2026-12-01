"""Compare the complete finite TLC and production mesh edge exports."""

import argparse
import json
import os
from pathlib import Path
import re

from admission_model_contract import Check, parse, publish, require, run
from proof_resources import measure


EXCHANGE = "cluster::mesh::exchange::refinement::exchange_owner_edges"
ADAPTER = "control::controller::peer_ownership::provisioned::mesh_refinement::regional_mesh_adapter_edges"


def owner_rows(binary, test, output, prefix):
    role = "rust-" + prefix.lower().replace("_", "-")
    result = measure([binary, "--exact", test, "--nocapture"], role, timeout=20, merge_stderr=True)
    (output / f"{prefix}.log").write_text(result.stdout)
    require(result.returncode == 0 and re.search(r"^test result: ok\. 1 passed; 0 failed; 0 ignored;", result.stdout, re.M),
            f"{test}: expected exactly one passing test; see {prefix}.log\n{result.stdout[-3000:]}")
    return [json.loads(line[len(prefix) + 1:]) for line in result.stdout.splitlines()
            if line.startswith(prefix + " ")]


def model_rows(log):
    _, outside = parse(log)
    rows = {kind: [] for kind in ("MESH_EDGE", "MESH_ADAPTER")}
    parts, depth = [], 0
    for line in outside:
        if not parts and not re.match(r'^<<\s*"MESH_', line):
            continue
        parts.append(line.replace("<<", "[").replace(">>", "]"))
        depth += line.count("<<") - line.count(">>")
        require(depth >= 0, "unbalanced TLC edge tuple")
        if depth == 0:
            kind, *row = json.loads("\n".join(parts))
            rows[kind].append(row)
            parts.clear()
    require(not parts, "incomplete TLC edge tuple")
    return rows


def encoded(value):
    return json.dumps(value, separators=(",", ":"))


def compare(output, kind, expected, actual):
    require(expected and len(expected) == len({encoded(row[0]) for row in expected}),
            f"{kind}: duplicate or absent TLC edge keys")
    require(len(actual) == len({encoded(row[0]) for row in actual}),
            f"{kind}: duplicate production edge keys")
    for owner, rows in (("model", expected), ("rust", actual)):
        (output / f"{kind}-{owner}.jsonl").write_text("".join(f"{encoded(row)}\n" for row in sorted(rows)))
    model = {encoded(row) for row in expected}
    rust = {encoded(row) for row in actual}
    require(model == rust,
            f"{kind}: {len(model - rust)} missing and {len(rust - model)} unexpected edges; "
            f"first missing: {sorted(model - rust)[:2]}; first unexpected: {sorted(rust - model)[:2]}")
    print(f"{kind}: {len(model)} complete labelled edges agree")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for arg in ("tlc", "model", "protocol", "cluster", "unit"):
        parser.add_argument(arg, type=lambda path: Path(path).resolve())
    args = parser.parse_args()
    output = Path(os.environ["TEST_UNDECLARED_OUTPUTS_DIR"])
    check = Check("mesh-edges", args.model.stem, ("ProjectionOK", "MonotoneEnrollment"),
                  constants="CONSTANTS\n    AllowStaleRefresh = FALSE", check_deadlock=False,
                  specification="ProbeSpec")
    result = run(args.tlc, args.model, output, check, (args.protocol,))
    observed, evidence, _ = result
    expected = model_rows(observed.log)
    edges, adapters = expected["MESH_EDGE"], expected["MESH_ADAPTER"]
    require((len(edges), len(adapters)) == (750, 6), "incomplete exchange or adapter fixture domain")
    require(evidence["distinct"] == 2 * (len(edges) + len(adapters)),
            f"expected two TLC states per fixture, got {evidence['distinct']} states "
            f"for {len(edges)} exchange and {len(adapters)} adapter edges")
    compare(output, "exchange", edges, owner_rows(args.cluster, EXCHANGE, output, "MESH_EDGE"))
    compare(output, "adapter", adapters, owner_rows(args.unit, ADAPTER, output, "MESH_ADAPTER"))
    publish(output, "mesh_exchange_proof", check, result, assumptions=(
        "one-step MeshSync local view and regional-lane fixture domains",
        "TLC and exact Rust owner fixtures must agree in both directions on the archived labelled edge sets",
        "authenticated source identity, role and deadlines are fixture inputs",
        "no claim about path computation, transport authentication, real-time delivery or liveness",
    ))


if __name__ == "__main__":
    main()
