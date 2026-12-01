"""Run Bombadil against the shipped Meet lobby and retain only replay decisions."""

import argparse
from contextlib import contextmanager
from functools import partial
from http.server import SimpleHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import threading

INVALID = "meet.invalid-endpoint"
CORRECTED = "meet.corrected-endpoint"
RECOVERY = "meet.checked-recovery"
UNTOUCHED = "meet.left-endpoint-alone"
PROPERTY = "endpointValidation"
INVERTED = "invertedValidation"
COMPLETED = "scenarioIncomplete"


class QuietStaticHandler(SimpleHTTPRequestHandler):
    def log_message(self, *_):
        pass


@contextmanager
def serve(export):
    handler = partial(QuietStaticHandler, directory=export)
    with ThreadingHTTPServer(("127.0.0.1", 0), handler) as server:
        thread = threading.Thread(target=server.serve_forever)
        thread.start()
        try:
            yield f"http://127.0.0.1:{server.server_port}"
        finally:
            server.shutdown()
            thread.join()


def require(condition, detail):
    if not condition:
        raise AssertionError(detail)


def project(source):
    replay = []
    for line in source.splitlines():
        metadata = json.loads(line)["metadata"]
        action = metadata["action"]
        custom = action.get("Custom", {}) if isinstance(action, dict) else {}
        name = custom.get("name")
        violations = [entry.get("name") for entry in metadata["violations"]]
        require(name in (None, INVALID, CORRECTED, RECOVERY, UNTOUCHED), "unexpected action")
        require(all(name in (PROPERTY, INVERTED, COMPLETED) for name in violations), "unexpected property name")
        if name is None and not violations:
            continue
        step = {"action": name, "violations": violations}
        if name == INVALID:
            variant, = custom["arguments"]
            require(type(variant) is int and 0 <= variant < 3, "unknown invalid-input variant")
            step["variant"] = variant
        if not replay or step != replay[-1]:
            replay.append(step)
    return replay


def run(args, origin, *, case, strategy, property_name, seconds=15, stop_on_completion=False):
    with tempfile.TemporaryDirectory(prefix="meet-bombadil-") as temp:
        temp = Path(temp)
        shutil.copyfile(args.spec, temp / "lobby.mjs")
        entrypoint = temp / "entrypoint.mjs"
        exports = [strategy, property_name] + ([COMPLETED] if stop_on_completion else [])
        entrypoint.write_text(f'export {{ {", ".join(exports)} }} from "./lobby.mjs";\n')
        trace = temp / "trace.bin"
        command = [args.bombadil, "browser", "test", "--headless", "--no-sandbox",
                   "--time-limit", f"{seconds}s", "--exit-on-violation", "--output-path", trace,
                   origin, entrypoint]
        env = {**os.environ, "CHROME": str(args.chromium), "TMPDIR": "/tmp"}
        result = subprocess.run(command, env=env, capture_output=True, text=True, timeout=seconds + 20)
        require(trace.is_file(), f"{case}: no Bombadil trace (exit {result.returncode})")
        decoded = subprocess.run([args.bombadil, "trace", trace, "--json"], env=env,
                                 capture_output=True, text=True, timeout=10)
        require(decoded.returncode == 0, f"{case}: Bombadil trace could not be decoded")
        # Raw traces embed screenshots and page state. Only the allowlisted
        # action order, input class and property names leave the temp directory.
        replay = project(decoded.stdout)
    evidence = {"case": case, "exit": result.returncode, "replay": replay}
    if output := os.environ.get("TEST_UNDECLARED_OUTPUTS_DIR"):
        Path(output, f"{case}.json").write_text(json.dumps(evidence, indent=2) + "\n")
    return evidence


def completed_actions(evidence):
    replay = evidence["replay"]
    require(evidence["exit"] == 2 and replay, f"fixed scenario did not finish: {evidence}")
    require(not any(step["violations"] for step in replay[:-1]) and replay[-1]["violations"] == [COMPLETED],
            f"unexpected fixed scenario verdict: {evidence}")
    return [step["action"] for step in replay]


def exercised(actions):
    return actions == [INVALID, CORRECTED, RECOVERY]


def require_inverted_violation(evidence):
    replay = evidence["replay"]
    invalid = {"action": INVALID, "variant": 0, "violations": []}
    # Bombadil can record a clean observation of this action before the failing one.
    require(evidence["exit"] == 2 and replay
            and all(step == invalid for step in replay[:-1])
            and replay[-1] == {**invalid, "violations": [INVERTED]},
            f"inverted property did not fail on the observed invalid input: {evidence}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("export", "bombadil", "chromium", "spec"):
        parser.add_argument(name, type=lambda value: Path(value).absolute())
    parser.add_argument("--explore", action="store_true")
    args = parser.parse_args()

    with serve(args.export) as origin:
        if args.explore:
            evidence = run(args, origin, case="exploration", strategy="exploreLobby",
                           property_name=PROPERTY, seconds=20)
            print(json.dumps(evidence, indent=2))
            require(evidence["exit"] == 0, "Bombadil exploration did not finish cleanly")
            return
        positive = run(args, origin, case="lobby", strategy="driveLobby", property_name=PROPERTY,
                       stop_on_completion=True)
        require(exercised(completed_actions(positive)), "did not exercise invalid input and recovery")
        print("lobby: invalid feedback and recovery exercised")
        negative = run(args, origin, case="inverted", strategy="driveLobby", property_name=INVERTED)
        require_inverted_violation(negative)
        print("inverted: Bombadil reported the expected property violation")
        missing = run(args, origin, case="missing-premise", strategy="keepEndpoint", property_name=PROPERTY,
                      stop_on_completion=True)
        actions = completed_actions(missing)
        require(actions == [UNTOUCHED] and not exercised(actions), "the unchanged lobby incorrectly qualified")
        print("missing premise: completion without the edit did not qualify")


if __name__ == "__main__":
    main()
