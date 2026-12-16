import hashlib
import importlib.util
import io
import json
from pathlib import Path
import re
import tempfile
import tomllib
import unittest
from unittest.mock import patch


spec = importlib.util.spec_from_file_location("rust_pins", Path(__file__).parents[1] / "update-rust-pins.py")
pins = importlib.util.module_from_spec(spec)
spec.loader.exec_module(pins)


class RustArchivePinsTests(unittest.TestCase):
    def setUp(self):
        self.artifacts = []
        self.expected = {}
        hosts = ["x86_64-unknown-linux-gnu", "aarch64-unknown-linux-gnu", "x86_64-apple-darwin", "aarch64-apple-darwin"]
        for component in ["cargo", "clippy-preview", "llvm-tools-preview", "rust-analyzer-preview",
                          "rust-src", "rust-std", "rustc", "rustfmt-preview"]:
            targets = ["*"] if component == "rust-src" else hosts.copy()
            if component == "rust-std":
                targets.append("wasm32-unknown-unknown")
            for target in targets:
                suffix = "" if target == "*" else "-" + target
                archive = f"{component.removesuffix('-preview')}-1.99.0{suffix}.tar.xz"
                digest = f"{len(self.artifacts):064x}"
                self.expected[archive] = digest
                self.artifacts.append(
                    f'[pkg.{json.dumps(component)}.target.{json.dumps(target)}]\n'
                    f'available = true\nxz_url = "https://static.rust-lang.org/dist/{archive}"\n'
                    f'xz_hash = "{digest}"\n'
                )

    def fetch(self, manifest):
        with patch.object(pins, "urlopen", return_value=io.BytesIO(manifest.encode())) as download:
            result = pins.rust_archive_hashes("1.99.0")
        download.assert_called_once_with("https://static.rust-lang.org/dist/channel-rust-1.99.0.toml")
        return result

    def test_archive_keys_cover_linux_and_macos_hosts_wasm_and_shared_source(self):
        result = self.fetch("\n".join(reversed(self.artifacts)))
        self.assertEqual(result, self.expected)
        self.assertEqual(list(result), sorted(result))
        self.assertIn("rust-src-1.99.0.tar.xz", result)
        self.assertIn("rust-std-1.99.0-wasm32-unknown-unknown.tar.xz", result)
        self.assertIn("rustfmt-1.99.0-aarch64-unknown-linux-gnu.tar.xz", result)

    def test_unavailable_required_archive_fails(self):
        manifest = "\n".join(self.artifacts).replace("available = true", "available = false", 1)
        with self.assertRaisesRegex(ValueError, "lacks cargo for x86_64-unknown-linux-gnu"):
            self.fetch(manifest)

    def test_missing_required_archive_fails(self):
        with self.assertRaises(KeyError):
            self.fetch("\n".join(self.artifacts[1:]))

    def test_invalid_checksum_fails(self):
        manifest = "\n".join(self.artifacts).replace("0" * 64, "invalid", 1)
        with self.assertRaisesRegex(ValueError, "invalid Rust archive checksum"):
            self.fetch(manifest)


class UpstreamInputsTests(unittest.TestCase):
    root = Path(__file__).parents[2]

    def test_module_lock_does_not_watch_worktree_output(self):
        extensions = json.loads((self.root / "MODULE.bazel.lock").read_text())["moduleExtensions"]
        for name, variants in extensions.items():
            for variant in variants.values():
                for entry in variant.get("recordedInputs", []):
                    self.assertNotIn("@@//.bazel/", entry, f"{name} tracks disposable output: {entry}")

    def test_cargo_source_resolutions_are_unmodified_upstreams(self):
        workspace = tomllib.loads((self.root / "Cargo.toml").read_text())
        self.assertNotIn("replace", workspace)
        self.assertEqual(set(workspace["patch"]), {"crates-io"})
        overrides = workspace["patch"]["crates-io"]
        self.assertEqual(set(overrides), {"bolero-generator-derive", "dimpl"})
        self.assertEqual(overrides["bolero-generator-derive"], {
            "git": "https://github.com/camshaft/bolero.git", "rev": "968b6b3510acbc22123e035278b1665e671a4c21",
        })
        self.assertEqual(overrides["dimpl"]["git"], "https://github.com/algesten/dimpl.git")
        self.assertEqual(set(overrides["dimpl"]), {"git", "rev"})
        packages = tomllib.loads((self.root / "Cargo.lock").read_text())["package"]
        for name, spec in overrides.items():
            self.assertRegex(spec["rev"], r"^[a-f0-9]{40}$")
            self.assertEqual([p.get("source") for p in packages if p["name"] == name],
                             ["git+{git}?rev={rev}#{rev}".format(**spec)])

    def test_rtc_repositories_match_cargo_and_only_apply_generated_visibility(self):
        directory = self.root / "tools/patches"
        diff = directory / "str0m-rtc-visibility.patch"
        self.assertEqual([p for p in directory.rglob("*") if p.is_file()], [diff] if diff.exists() else [])
        self.assertNotRegex((self.root / "MODULE.bazel").read_text(),
                            r"\b(?:\w+_override|override_repo)\s*\(|\b(?:patches|patch_cmds\w*|patch_tool|remote_patches)\s*=")
        packages = tomllib.loads((self.root / "Cargo.lock").read_text())["package"]
        workspace = tomllib.loads((self.root / "Cargo.toml").read_text())
        rtc = pins.rtc_packages(packages, workspace["workspace"]["dependencies"])
        version = rtc["str0m"]["version"]
        self.assertNotIn("fastrand", {dep.split()[0] for dep in rtc["str0m"]["dependencies"]})
        generated = (self.root / "tools/rust-pins.MODULE.bazel").read_text()
        annotation = pins.rtc_patch_annotation(version, diff.exists())
        self.assertEqual("".join(line for line in generated.splitlines(True) if "patch" in line), annotation)

        # Check effective repository attributes, including the build-tool and Wasm universes.
        extensions = json.loads((self.root / "MODULE.bazel.lock").read_text())["moduleExtensions"]
        applied = {}
        repositories = []
        for variants in extensions.values():
            for variant in variants.values():
                for name, repo in variant.get("generatedRepoSpecs", {}).items():
                    attrs = repo["attributes"]
                    if re.search(r"__(?:str0m(?:-proto|-aws-lc-rs)?|is|dimpl)-[0-9]", name):
                        repositories.append((name, attrs.get("remote"), attrs.get("commit")))
                    changes = {k: attrs[k] for k in ("patches", "patch_cmds", "patch_cmds_win", "patch_tool", "remote_patches")
                               if attrs.get(k)}
                    if changes:
                        self.assertNotIn(name, applied)
                        applied[name] = changes, attrs.get("patch_args")
        revision = workspace["workspace"]["dependencies"]["str0m"]["rev"]
        dimpl, = [p for p in packages if p["name"] == "dimpl"]
        provider, = [p for p in packages if p["name"] == "str0m-aws-lc-rs"]
        self.assertEqual(provider["source"], rtc["str0m"]["source"])
        self.assertCountEqual(repositories, [
            (f"pulsebeam_crates__{p['name']}-{p['version']}", "https://github.com/algesten/str0m.git", revision)
            for p in [*rtc.values(), provider]
        ] + [(f"pulsebeam_crates__dimpl-{dimpl['version']}", "https://github.com/algesten/dimpl.git",
              workspace["patch"]["crates-io"]["dimpl"]["rev"])])
        expected = {f"pulsebeam_crates__str0m-{version}": ({"patches": [f"@@//tools:patches/{diff.name}"]}, ["-p1"])}
        self.assertEqual(applied, expected if diff.exists() else {})


class RtcPatchAnnotationTests(unittest.TestCase):
    def test_no_annotation_without_visibility_changes(self):
        self.assertEqual(pins.rtc_patch_annotation("9.8.7", False), "")
        self.assertEqual(
            pins.rtc_patch_annotation("9.8.7", True),
            'crate.annotation(crate = "str0m", version = "=9.8.7", '
            'patches = ["//tools:patches/str0m-rtc-visibility.patch"], patch_args = ["-p1"], '
            'repositories = ["pulsebeam_crates"])\n',
        )


class RtcVisibilityTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        (self.root / "tools/patches").mkdir(parents=True)
        self.source = self.root / "upstream"
        marked = {
            "src/lib.rs": b"mod dtls;\n@mod sdp;\n#[path = \"rtp/mod.rs\"]\n@mod rtp_;\nmod unrelated;\n",
            "src/rtp/mod.rs": b"mod srtp;\n@pub(crate) use srtp::SrtpContext;\n@mod rtcp;\npub(crate) use header::extend_u16;\n",
            "src/rtp/rtcp/mod.rs": b"""@mod twcc;
impl Rtcp {
    pub(crate) fn read_packet() {}
    @pub(crate) fn write_packet() {}
}
macro_rules! demo { () => {
    pub(crate) fn write_packet() {}
} }
""",
            "src/sdp/mod.rs": b"""mod data;
pub(crate) use data::RtpMap;
@pub(crate) use data::{FormatParam, Sdp, Session, SessionAttribute, Setup};
@pub(crate) use data::{MediaAttribute, MediaLine, MediaType, Msid, Proto};""",
            "src/sdp/data.rs": b"""impl Other {
    pub(crate) fn parse() {}
}
impl Sdp {
    @pub(crate) fn parse() {
        pub(crate) fn setup() {}
    }
    @pub(crate) fn assert_consistency() {}
    @pub(crate) fn setup() {}
    pub fn ice_creds() {}
    @pub(crate) fn fingerprint() {}
}
""",
        }
        self.assertEqual(set(marked), set(pins.STR0M_DECLARATIONS))
        self.files = {name: data.replace(b"@", b"") for name, data in marked.items()}
        self.expected = {name: re.sub(rb"@(?:pub\(crate\) )?", b"pub ", data) for name, data in marked.items()}
        self.files["src/crypto/mod.rs"] = self.expected["src/crypto/mod.rs"] = b"mod hidden;\n"
        hashes = {name: hashlib.sha256(self.expected[name]).hexdigest() for name in marked}
        self.enterContext(patch.object(pins, "STR0M_PUBLIC_SHA256", hashes))
        for name, data in self.files.items():
            path = self.source / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(data)
        revision = "a" * 40
        self.deps = {
            name: {"git": "https://github.com/algesten/str0m.git", "rev": revision,
                   "default-features": False, "features": features}
            for name, features in [("str0m", ["aws-lc-rs"]), ("is", ["sha1"]), ("str0m-proto", [])]
        }
        self.source_id = f"git+https://github.com/algesten/str0m.git?rev={revision}#{revision}"
        self.lock = [{"name": name, "version": version, "source": self.source_id}
                     for name, version in [("str0m", "9.8.7"), ("is", "1.2.3"), ("str0m-proto", "1.2.0")]]
        self.metadata = {
            "packages": [p | {"id": p["name"], "manifest_path": str(self.source / "Cargo.toml")} for p in self.lock],
            "resolve": {"nodes": [{"id": name, "features": spec["features"]} for name, spec in self.deps.items()]},
        }

    def apply_patch(self, patch):
        # A strict fixture-only unified-diff reader checks every consumed source line.
        lines = patch.splitlines(keepends=True)
        lines = [line[:-1] if i + 1 < len(lines) and lines[i + 1].startswith(b"\\ No newline") else line
                 for i, line in enumerate(lines) if not line.startswith(b"\\ No newline")]
        i = 0
        while i < len(lines):
            self.assertTrue(lines[i].startswith(b"diff --git a/"))
            i += 1
            self.assertTrue(lines[i].startswith(b"--- a/"))
            relative = lines[i][6:].strip().decode()
            self.assertEqual(lines[i + 1], b"+++ b/" + relative.encode() + b"\n")
            path = self.source / relative
            before = path.read_bytes().splitlines(keepends=True)
            output = []
            cursor = 0
            i += 2
            while i < len(lines) and lines[i].startswith(b"@@"):
                header = re.fullmatch(rb"@@ -(\d+)(?:,(\d+))? \+(\d+)(?:,(\d+))? @@\n", lines[i])
                self.assertIsNotNone(header)
                start = int(header[1]) - 1
                output.extend(before[cursor:start])
                cursor = start
                i += 1
                while i < len(lines) and not lines[i].startswith((b"@@", b"diff --git a/")):
                    kind, content = lines[i][:1], lines[i][1:]
                    if kind in (b" ", b"-"):
                        self.assertEqual(before[cursor], content)
                        cursor += 1
                    if kind in (b" ", b"+"):
                        output.append(content)
                    i += 1
            path.write_bytes(b"".join(output + before[cursor:]))

    def test_patch_application_preserves_scope_bytes_and_is_idempotent(self):
        patch = pins.str0m_visibility_patch(self.source)
        self.assertEqual(patch, pins.str0m_visibility_patch(self.source))
        for name, data in self.files.items():
            self.assertEqual((self.source / name).read_bytes(), data)
        self.apply_patch(patch)
        paths = re.findall(rb"^--- a/(.*)$", patch, re.MULTILINE)
        self.assertEqual(paths, sorted(name.encode() for name in pins.STR0M_DECLARATIONS))
        for name, data in self.expected.items():
            self.assertEqual((self.source / name).read_bytes(), data, name)
        self.assertEqual(pins.str0m_visibility_patch(self.source), b"")

    def test_missing_or_drifted_declarations_fail_closed(self):
        for name in pins.STR0M_DECLARATIONS:
            path = self.source / name
            path.unlink()
            with self.assertRaisesRegex(ValueError, "str0m visibility: missing"):
                pins.str0m_visibility_patch(self.source)
            path.write_bytes(self.files[name])
        for name, old, new in [
            ("lib", b"mod sdp;", b"mod sdp;\nmod sdp;"),
            ("lib", b"mod sdp;", b"macro_rules! m { () => {\nmod sdp;\n} }"),
            ("sdp/mod", b"MediaType", b"Unexpected, MediaType"),
            ("sdp/data", b"impl Sdp {", b"impl Sdp {\n    fn setup() {}"),
            ("sdp/data", b"impl Sdp {", b"impl Other {"),
            ("sdp/data", b"assert_consistency", b"renamed"),
            ("sdp/data", b"fn setup() {}", b"fn setup() { changed(); }"),
            ("rtp/rtcp/mod", b"fn read_packet() {}", b"fn read_packet() { changed!(); }"),
        ]:
            with self.subTest(name=name, replacement=new):
                path = self.source / f"src/{name}.rs"
                original = path.read_bytes()
                path.write_bytes(original.replace(old, new, 1))
                with self.assertRaisesRegex(ValueError, "str0m visibility:"):
                    pins.str0m_visibility_patch(self.source)
                path.write_bytes(original)

    def test_resolved_identity_selects_source_and_removes_empty_patch(self):
        deps = self.deps
        selected, changed = pins.rtc_visibility(self.root, self.lock, deps, self.metadata)
        output = self.root / "tools/patches/str0m-rtc-visibility.patch"
        first = output.read_bytes()
        self.assertEqual(selected, self.lock[0])
        self.assertTrue(changed)
        pins.rtc_visibility(self.root, self.lock, deps, self.metadata)
        self.assertEqual(output.read_bytes(), first)
        self.apply_patch(first)
        _, changed = pins.rtc_visibility(self.root, self.lock, deps, self.metadata)
        self.assertFalse(changed)
        self.assertFalse(output.exists())

    def test_one_matching_upstream_identity_per_package(self):
        deps = self.deps
        for package in self.lock:
            name = package["name"]
            for change in ({"git": "https://example.test/other"}, {"rev": "b" * 40},
                           {"rev": "abc123"}, {"default-features": True}, {"features": ["fastrand"]}):
                with self.subTest(name=name, change=change), self.assertRaises(ValueError):
                    pins.rtc_packages(self.lock, deps | {name: deps[name] | change})
            packages = self.metadata["packages"]
            decoy = package | {"source": "git+https://example.test/other"}
            other = [p for p in packages if p["name"] != name]
            for resolved in (other, other + [decoy], packages + [decoy]):
                with self.assertRaisesRegex(ValueError, f"expected one resolved RTC {name} manifest"):
                    pins.rtc_visibility(self.root, self.lock, deps, self.metadata | {"packages": resolved})
            rest = [p for p in self.lock if p != package]
            for lock in (rest, self.lock + [package]):
                with self.assertRaisesRegex(ValueError, "expected one locked"):
                    pins.rtc_visibility(self.root, lock, deps, self.metadata)
            for source in (self.source_id.split("#")[0] + "#different", self.source_id.replace("algesten", "fork")):
                with self.assertRaisesRegex(ValueError, "must resolve from the same Git source"):
                    pins.rtc_visibility(self.root, rest + [package | {"source": source}], deps, self.metadata)

    def test_transitive_features_are_checked_before_writing(self):
        for node in self.metadata["resolve"]["nodes"]:
            node["features"] = node["features"] + ["fastrand"]
            with self.assertRaisesRegex(ValueError, f"unexpected resolved {node['id']} features"):
                pins.rtc_visibility(self.root, self.lock, self.deps, self.metadata)
            node["features"] = node["features"][:-1]
        self.assertFalse((self.root / "tools/patches/str0m-rtc-visibility.patch").exists())


DEPENDENCY_TABLES = {"dependencies", "dev-dependencies", "build-dependencies"}
RUST_PROOF_IMPORT = re.compile(r"\bproptest\s*(?:::|!)|\b(?:extern\s+crate|use)\s+proptest\b")
LEGACY_SEED_READER = re.compile(r"proptest-regressions|properties\.regressions")
BAZEL_PROOF_LABEL = re.compile(r'''["'](?:[@:/][^"']*[:/]proptest(?:[-_.][^"']*)?|proptest)["']''')


def proptest_manifest_references(document, prefix=()):
    for name, value in document.items():
        field = (*prefix, name)
        if name in DEPENDENCY_TABLES:
            for alias, declaration in value.items():
                package = declaration.get("package", alias) if isinstance(declaration, dict) else alias
                if package == "proptest":
                    yield ".".join((*field, alias))
        elif name == "features" and not prefix:
            for feature, dependencies in value.items():
                if feature == "proptest" or any(
                    edge.removeprefix("dep:").split("/", 1)[0].removesuffix("?") == "proptest"
                    for edge in dependencies
                ):
                    yield f"features.{feature}"
        elif isinstance(value, dict):
            yield from proptest_manifest_references(value, field)


class FirstPartyDependencyTests(unittest.TestCase):
    def test_renamed_target_and_feature_gated_dependency_are_detected(self):
        manifest = tomllib.loads('''
            [target.'cfg(unix)'.dev-dependencies]
            old_properties = { package = "proptest", version = "1" }
            [dependencies]
            optional_properties = { package = "proptest", version = "1", optional = true }
            [features]
            old-properties = ["dep:optional_properties"]
            legacy = ["proptest?/std"]
        ''')
        self.assertCountEqual(proptest_manifest_references(manifest), [
            "target.cfg(unix).dev-dependencies.old_properties",
            "dependencies.optional_properties",
            "features.legacy",
        ])

    def test_workspace_has_no_proptest_edges_imports_or_seed_readers(self):
        root = Path(__file__).parents[2]
        workspace = tomllib.loads((root / "Cargo.toml").read_text())
        owners = [root, *(root / member for member in workspace["workspace"]["members"])]
        for owner in owners:
            with self.subTest(owner=owner.relative_to(root)):
                manifest = tomllib.loads((owner / "Cargo.toml").read_text())
                self.assertEqual(list(proptest_manifest_references(manifest)), [])
                self.assertNotRegex((owner / "BUILD.bazel").read_text(), BAZEL_PROOF_LABEL)
                if owner != root:
                    for source_dir in ("src", "tests", "benches", "examples"):
                        for source in (owner / source_dir).rglob("*.rs"):
                            content = source.read_text()
                            self.assertNotRegex(content, RUST_PROOF_IMPORT, source)
                            self.assertNotRegex(content, LEGACY_SEED_READER, source)
        for path in ("MODULE.bazel", "tools/rust-pins.MODULE.bazel", "tools/wasm-deps.bzl"):
            self.assertNotRegex((root / path).read_text(), BAZEL_PROOF_LABEL, path)


if __name__ == "__main__":
    unittest.main()
