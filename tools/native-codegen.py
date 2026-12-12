"""Run UniFFI's CLI with a declared, isolated Cargo metadata workspace.

Library-mode UniFFI still queries Cargo for namespace configuration. Cargo is
used only for --metadata-no-deps, never as a second compilation pipeline.
"""

import argparse
from pathlib import Path
import re
import subprocess

from tools.binding_workspace import metadata_workspace


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--generator", required=True)
    parser.add_argument("--cargo", required=True)
    parser.add_argument("--rustc", required=True)
    parser.add_argument("--library", required=True)
    parser.add_argument("--output", required=True)
    parser.add_argument("--node", action="store_true", help="use the pinned UBRN N-API generator")
    args = parser.parse_args()
    generator = Path(args.generator).resolve()
    library = Path(args.library).resolve()
    output = Path(args.output).resolve()
    output.mkdir(parents=True, exist_ok=True)
    with metadata_workspace("native", args.cargo, args.rustc) as (workspace, env):
        command = (
            [str(generator), "generate", "napi", "bindings", "--library",
             str(library), "--ts-dir", str(output), "--lib-colocated", "--no-format"]
            if args.node else
            [str(generator), "generate", "--library", "--metadata-no-deps",
             "--language", "kotlin", "--language", "swift", "--language", "python",
             "--no-format", "--out-dir", str(output), str(library)]
        )
        subprocess.run(command, cwd=workspace, env=env, check=True)
    if args.node:
        for namespace in ("pulsebeam_agent_native", "pulsebeam_agent_core"):
            for suffix in (".ts", "-ffi.ts"):
                if not (output / f"{namespace}{suffix}").is_file():
                    raise RuntimeError(f"UBRN did not emit {namespace}{suffix}")
        return
    core = output / "uniffi/pulsebeam_agent_core/pulsebeam_agent_core.kt"
    native = output / "dev/pulsebeam/agent/pulsebeam_agent_native.kt"
    if not core.is_file() or not native.is_file():
        raise RuntimeError("UniFFI did not emit both the core and native Kotlin namespaces")
    text = native.read_text()
    if "import uniffi.pulsebeam_agent_core.AgentConfig" not in text:
        raise RuntimeError("native Kotlin bindings do not import the shared core AgentConfig")
    if re.search(r"^data class (AgentConfig|DesiredState|MediaFrame|Snapshot)\b", text, re.MULTILINE):
        raise RuntimeError("native Kotlin bindings duplicated a shared core DTO")
    for name in ("PulseBeamAgent.swift", "pulsebeam_agent_core.swift", "pulsebeam_agent_native.py", "pulsebeam_agent_core.py"):
        if not (output / name).is_file():
            raise RuntimeError(f"UniFFI did not emit {name}")

    signatures = {
        native: (
            "`publish`(`options`: DataPublishOptions? = null)",
            "`subscribe`(): DataSubscription",
            "`send`(`data`: kotlin.ByteArray, `options`: DataSendOptions? = null)",
        ),
        core: (
            "`capturedAt`: CaptureTimestamp? = null",
            "`fragmentDescriptors`: List<DataFragmentDescriptor>? = null",
            "`nanos`: kotlin.Long",
            "`uncertaintyNs`: kotlin.UInt? = null",
        ),
        output / "PulseBeamAgent.swift": (
            "publish(options: DataPublishOptions? = nil)",
            "subscribe() throws -> DataSubscription",
            "send(data: Data, options: DataSendOptions? = nil)",
        ),
        output / "pulsebeam_agent_core.swift": (
            "init(capturedAt: CaptureTimestamp? = nil, fragmentDescriptors: [DataFragmentDescriptor]? = nil)",
            "init(clock: CaptureClock, nanos: Int64, uncertaintyNs: UInt32? = nil)",
        ),
    }
    for source, expected in signatures.items():
        generated = source.read_text()
        if source.suffix == ".swift":
            generated = " ".join(re.sub(r"/\*\*.*?\*/", "", generated, flags=re.DOTALL).split())
        for signature in expected:
            if signature not in generated:
                raise RuntimeError(f"{source.name} lacks data API signature {signature}")


if __name__ == "__main__":
    main()
