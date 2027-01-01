"""Synthetic checker controls, not native release proof runs."""

import hashlib
import json
from pathlib import Path
import shutil
import tempfile
import unittest
from unittest.mock import patch
from uuid import UUID

from proof_receipt import ReceiptError
from qa_evidence import sha256
from release_qa_evidence import (ARCHES, CLOSURE, CONFIG, FRESH_OPTIONS, INDEX, OUTPUTS, artifact_name,
                                 bep_name, check_release, groups, metadata, receipt_path)


COMMIT, TREE = "a" * 40, "b" * 40
VERSION, BAZEL = "1.2.3", "9.3.0"


def event(kind, data, *, key=None, field=None, children=()):
    return {"id": {kind: key or {}}, field or kind: data, "children": list(children)}


def fixture_bep(arch, group, owners, invocation):
    identity = metadata(COMMIT, TREE, arch)
    config_id = {"id": "f" * 64}
    output_config = "k8-opt" if arch == "x86_64" else "aarch64-opt"
    runner = Path("/fictional/runner/checkout")
    labels = [f"//release:{owner}" for owner in owners]
    flags = [*CONFIG, *FRESH_OPTIONS, f"--invocation_id={invocation}",
             f"--build_event_json_file=/fictional/runner/tmp/{bep_name(group)}",
             *(f"--build_metadata={key}={value}" for key, value in identity.items())]
    status = {"STABLE_SIM_REVISION": COMMIT, "STABLE_SIM_DIRTY": "false",
              "STABLE_SIM_FINGERPRINT": hashlib.sha256((COMMIT + "\0").encode()).hexdigest()}
    events = [
        event("started", {"uuid": invocation, "command": "test", "buildToolVersion": BAZEL,
                          "workingDirectory": str(runner), "workspaceDirectory": str(runner), "startTimeMillis": "100"}),
        event("optionsParsed", {"explicitCmdLine": flags, "cmdLine": flags + [
            "--compilation_mode=opt", "--remote_cache=", "--remote_executor=", "--workspace_status_command=tools/simulation-status.sh"]}),
        event("buildMetadata", {"metadata": identity}),
        event("workspaceStatus", {"item": [{"key": key, "value": value} for key, value in status.items()]}),
        event("pattern", {}, key={"pattern": labels}, field="expanded",
              children=[{"targetConfigured": {"label": label}} for label in labels]),
        event("configuration", {"makeVariable": {"TARGET_CPU": arch, "COMPILATION_MODE": "opt",
               "BINDIR": f"bazel-out/{output_config}/bin"}}, key=config_id),
    ]
    for owner, label in zip(owners, labels, strict=True):
        configured = {"label": label, "configuration": config_id}
        run = configured | {"run": 1, "shard": 1, "attempt": 1}
        logdir = runner / ".bazel/output/execroot/_main/bazel-out" / output_config / "testlogs/release" / owner
        files = [{"name": name, "uri": (logdir / name).as_uri()} for name in sorted({"test.log", OUTPUTS[owner]})]
        events.extend([
            event("targetConfigured", {"testSize": "SMALL"}, key={"label": label},
                  field="configured", children=[{"targetCompleted": configured}]),
            event("targetCompleted", {"success": True}, key=configured, field="completed",
                  children=[{"testResult": run}, {"testSummary": configured}]),
            event("testResult", {"status": "PASSED", "testAttemptStartMillisEpoch": "105", "testActionOutput": files,
                                 "executionInfo": {"strategy": "linux-sandbox"}}, key=run),
            event("testSummary", {"overallStatus": "PASSED", "totalRunCount": 1,
                                  "passed": [{"uri": (logdir / "test.log").as_uri()}]}, key=configured),
        ])
    events.append(event("buildFinished", {"overallSuccess": True, "exitCode": {"name": "SUCCESS"},
                                          "finishTimeMillis": "120"}, field="finished") | {"lastMessage": True})
    return events


def write_json(path, data):
    path.write_text(json.dumps(data) + "\n")


def write_bep(path, events):
    path.write_text("".join(json.dumps(item) + "\n" for item in events))


def install(arch):
    target = f"{arch}-unknown-linux-gnu"
    binary = ("1" if arch == "x86_64" else "2") * 64
    return {"target": target, "version": VERSION, "tag": f"pulsebeam-v{VERSION}", "archive": f"pulsebeam-{target}.tar.xz",
            "archive_sha256": ("3" if arch == "x86_64" else "4") * 64, "binary_sha256": binary,
            "installer_sha256": "5" * 64, "installed_sha256": binary, "upgrade_sha256": "6" * 64,
            "controls": ["live-production-listeners", "public-metrics-refused", "path-installed", "path-opt-out",
                         "replacement-atomic", "bad-checksum-refused"]}


class ReleaseEvidenceContract(unittest.TestCase):
    def setUp(self):
        root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.artifacts = root / "artifacts"
        self.artifacts.mkdir()
        self.workspace = root / "candidate"
        for package in ("crates/pulsebeam", "release"):
            (self.workspace / package).mkdir(parents=True)
        (self.workspace / ".bazelversion").write_text(BAZEL + "\n")
        (self.workspace / "crates/pulsebeam/Cargo.toml").write_text(f'[package]\nversion = "{VERSION}"\n')
        targets = [f"{arch}-unknown-linux-gnu" for arch in ARCHES]
        (self.workspace / "release/distribution.toml").write_text(
            '[distribution]\ntag-prefix = "pulsebeam-v"\n'
            + "".join(f'[[targets]]\ntarget = "{target}"\n' for target in targets))
        self.git = self.enterContext(patch("release_qa_evidence.git", side_effect=self.clean_git))
        for arch in ARCHES:
            self.make_job(arch)

    def clean_git(self, workspace, *args):
        self.assertEqual(workspace, self.workspace.resolve())
        return {"--show-toplevel": str(workspace), "HEAD": COMMIT, "HEAD^{tree}": TREE, "--untracked-files=all": ""}[args[-1]]

    def job(self, arch):
        return self.artifacts / artifact_name(arch)

    def make_job(self, arch):
        job = self.job(arch)
        job.mkdir()
        invocations = {}
        data = install(arch)
        for group, owners in groups(arch).items():
            invocation = invocations[group] = str(UUID(int=1 + len(invocations) + 2 * ARCHES.index(arch)))
            write_bep(job / bep_name(group), fixture_bep(arch, group, owners, invocation))
            for owner in owners:
                (job / receipt_path(owner)).parent.mkdir(parents=True)
        write_json(job / receipt_path("install_contract"), data)
        (job / receipt_path("elf_contract")).write_text(f"pulsebeam {VERSION}\n"
            "Mold linkage, GNU runtime baseline and provisioning-independent ELF metadata passed.\n")
        (job / receipt_path("plan_contract")).write_text("..\n---\nRan 2 tests in 0.1s\n\nOK\n")
        if arch == "x86_64":
            write_json(job / receipt_path("regional_media_contract"), {"regional_media": "passed"} |
                       {key: data[key] for key in ("target", "archive_sha256", "binary_sha256")})
            write_json(job / receipt_path("oci_artifact_contract"), {
                "platform": "linux/amd64", "binary_sha256": data["binary_sha256"], "controls": [
                    "configured-nonroot-entrypoint", "root-user-refused", "bad-blob-size-refused"],
                **{key: "sha256:" + str(n) * 64 for n, key in enumerate(
                    ("base_manifest", "image_manifest", "config", "application_layer"), start=1)},
            })
        else:
            (job / CLOSURE).write_text("\n".join(f"{label} (0000000)" for label in (
                *(f"//release:{owner}" for owner in groups(arch)["portable"]), "//crates/pulsebeam:server", "//release:local")))
        write_json(job / INDEX, {"schema": 1, "identity": metadata(COMMIT, TREE, arch), "invocations": invocations,
                                "sha256": {p.relative_to(job).as_posix(): sha256(p) for p in job.rglob("*") if p.is_file()}})

    def reindex(self, arch, name):
        job = self.job(arch)
        index = json.loads((job / INDEX).read_bytes())
        index["sha256"][name] = sha256(job / name)
        write_json(job / INDEX, index)

    def edit_bep(self, kind, update, arch="aarch64"):
        path = self.job(arch) / bep_name("portable")
        events = [json.loads(line) for line in path.read_text().splitlines()]
        first = next(item for item in events if kind in item["id"])
        update(first[kind])
        write_bep(path, events)
        self.reindex(arch, path.name)

    def check(self):
        return check_release(self.artifacts, self.workspace)

    def assert_rejected(self, reason):
        with self.assertRaisesRegex(ReceiptError, reason):
            self.check()

    def test_synthetic_schema_checks_both_architectures(self):
        report = self.check()
        self.assertEqual({arch: sum(test["architecture"] == arch for test in report["tests"]) for arch in ARCHES},
                         {"x86_64": 5, "aarch64": 3})

    def test_missing_and_substituted_architecture(self):
        shutil.rmtree(self.job("aarch64"))
        self.assert_rejected("missing .*aarch64")
        shutil.copytree(self.job("x86_64"), self.job("aarch64"))
        self.assert_rejected("excluded/unexpected")

    def test_arm_bep_with_x86_target_configuration_is_not_native(self):
        self.edit_bep("configuration", lambda cfg: cfg["makeVariable"].update(TARGET_CPU="x86_64"))
        self.assert_rejected("wrong target architecture")

    def test_changed_pinned_tree_is_not_reusable(self):
        self.edit_bep("buildMetadata", lambda build: build["metadata"].update(QA_TREE="c" * 40))
        self.assert_rejected("wrong native release BEP identity")

    def test_changed_pinned_commit_is_not_reusable(self):
        self.git.side_effect = lambda workspace, *args: "c" * 40 if args[-1] == "HEAD" else self.clean_git(workspace, *args)
        self.assert_rejected("wrong native x86_64 artifact identity")

    def test_effective_filter_not_in_explicit_flags(self):
        self.edit_bep("optionsParsed", lambda options: options["cmdLine"].append("--test_arg=--list"))
        self.assert_rejected("--test_arg")

    def test_remote_configuration_override(self):
        self.edit_bep("optionsParsed", lambda options: options["cmdLine"].append("--remote_cache=grpc://wrong"))
        self.assert_rejected("wrong effective native release option")

    def test_cached_and_stale_results(self):
        self.edit_bep("testResult", lambda result: result.update(cachedLocally=True))
        self.edit_bep("testSummary", lambda summary: summary.update(totalNumCached=1))
        self.assert_rejected("fresh local test result")
        self.edit_bep("testResult", lambda result: result.update(cachedLocally=False, testAttemptStartMillisEpoch="90"))
        self.edit_bep("testSummary", lambda summary: summary.update(totalNumCached=0))
        self.assert_rejected("stale executed test result")

    def test_substituted_bep_output(self):
        self.edit_bep("testResult", lambda result: result["testActionOutput"][1].update(uri="file:///elsewhere/receipt.json"))
        self.assert_rejected("substituted BEP output")

    def test_receipts_are_required_and_must_match(self):
        job = self.job("x86_64")
        name = receipt_path("oci_artifact_contract")
        original = json.loads((job / name).read_bytes())
        (job / name).unlink()
        self.assert_rejected("missing .*oci-artifact-receipt")
        write_json(job / name, original | {"binary_sha256": "9" * 64})
        self.assert_rejected("changed release artifact")
        self.reindex("x86_64", name)
        self.assert_rejected("OCI receipt is not for the passing installed x86 release binary")

    def test_arm_closure_must_exclude_native_client(self):
        with (self.job("aarch64") / CLOSURE).open("a") as stream:
            stream.write("\n//crates/pulsebeam-libwebrtc-sys:sys (0000000)\n")
        self.reindex("aarch64", CLOSURE)
        self.assert_rejected("libwebrtc in ARM release closure")


if __name__ == "__main__":
    unittest.main()
