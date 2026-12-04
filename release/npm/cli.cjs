#!/usr/bin/env node
"use strict";

const { spawnSync } = require("node:child_process");
const { constants } = require("node:os");
const { dirname, join } = require("node:path");
const { optionalDependencies, version } = require("./package.json");

const name = `@pulsebeam/cli-${process.platform}-${process.arch}`;

function fail(message) {
  console.error(`pulsebeam-cli: ${message}`);
  process.exit(1);
}

if (process.platform !== "linux" || !Object.hasOwn(optionalDependencies, name)) {
  fail(`unsupported platform: ${process.platform}/${process.arch}`);
}
if (!process.report.getReport().header.glibcVersionRuntime) {
  fail("Linux requires glibc");
}

let manifest;
try {
  manifest = require.resolve(`${name}/package.json`);
} catch (error) {
  if (error.code !== "MODULE_NOT_FOUND") throw error;
  fail(`missing ${name}@${version}; install with optional dependencies enabled`);
}
if (require(manifest).version !== version) {
  fail(`expected ${name}@${version}; reinstall with optional dependencies enabled`);
}

const child = spawnSync(join(dirname(manifest), "bin", "pulsebeam-cli"), process.argv.slice(2), {
  stdio: "inherit",
});
if (child.error) fail(child.error.message);
process.exitCode = child.status ?? (128 + (constants.signals[child.signal] ?? 0));
