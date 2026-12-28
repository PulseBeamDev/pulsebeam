"use strict";

const assert = require("node:assert/strict");
const { spawnSync } = require("node:child_process");
const { chmodSync, copyFileSync, mkdirSync, mkdtempSync, rmSync, writeFileSync } = require("node:fs");
const { tmpdir } = require("node:os");
const { join } = require("node:path");
const base = require("./package.json");

const root = mkdtempSync(join(tmpdir(), "pulsebeam-cli-test-"));
try {
  const launcher = join(root, "cli.cjs");
  const names = ["linux-x64", "linux-arm64"].map(
    platform => `@pulsebeam/cli-${platform}`,
  );
  copyFileSync(join(__dirname, "cli.cjs"), launcher);
  writeFileSync(join(root, "package.json"), JSON.stringify({
    ...base,
    optionalDependencies: Object.fromEntries(names.map(name => [name, base.version])),
  }));
  const run = args => spawnSync(process.execPath, [launcher, ...args], {
    encoding: "utf8",
    input: "stdin fixture\n",
  });

  for (const [platform, arch, glibc, error] of [
    ["darwin", "arm64", undefined, /unsupported platform: darwin\/arm64/],
    ["linux", "riscv64", "2.39", /unsupported platform: linux\/riscv64/],
    ["linux", "x64", undefined, /requires glibc/],
  ]) {
    const rejected = spawnSync(process.execPath, ["-e", `
      Object.defineProperty(process, "platform", { value: ${JSON.stringify(platform)} });
      Object.defineProperty(process, "arch", { value: ${JSON.stringify(arch)} });
      process.report.getReport = () => ({ header: { glibcVersionRuntime: ${JSON.stringify(glibc)} } });
      require(${JSON.stringify(launcher)});
    `], { encoding: "utf8" });
    assert.equal(rejected.status, 1);
    assert.match(rejected.stderr, error);
  }

  const name = `@pulsebeam/cli-${process.platform}-${process.arch}`;
  const missing = run([]);
  assert.equal(missing.status, 1);
  if (!names.includes(name)) {
    assert.match(missing.stderr, /unsupported platform/);
  } else if (process.platform === "linux" && !process.report.getReport().header.glibcVersionRuntime) {
    assert.match(missing.stderr, /requires glibc/);
  } else {
    assert.match(missing.stderr, /install with optional dependencies enabled/);
    const native = join(root, "node_modules", name);
    mkdirSync(join(native, "bin"), { recursive: true });
    const binary = join(native, "bin", "pulsebeam-cli");
    writeFileSync(binary, "#!/bin/sh\nprintf '<%s>\\n' \"$@\"\nIFS= read -r line\nprintf '%s\\n' \"$line\"\nexit 37\n");
    chmodSync(binary, 0o755);

    const manifest = join(native, "package.json");
    writeFileSync(manifest, JSON.stringify({ name, version: "0.0.0-fixture" }));
    assert.match(run([]).stderr, /reinstall with optional dependencies enabled/);
    writeFileSync(manifest, JSON.stringify({ name, version: base.version }));
    const result = run(["incident", "--arg", "two words", "", "; $HOME"]);
    assert.equal(result.stderr, "");
    assert.equal(result.status, 37);
    assert.equal(result.stdout, "<incident>\n<--arg>\n<two words>\n<>\n<; $HOME>\nstdin fixture\n");

    writeFileSync(binary, "#!/bin/sh\nkill -TERM $$\n");
    assert.equal(run([]).status, 143);
  }
} finally {
  rmSync(root, { recursive: true, force: true });
}
