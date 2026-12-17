import assert from "node:assert/strict";
import { copyFileSync, mkdirSync, mkdtempSync, readdirSync, rmSync, symlinkSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const here = dirname(fileURLToPath(import.meta.url));
const runfiles = resolve(here, "../../..");
const temporary = mkdtempSync(join(tmpdir(), "pulsebeam-node-contract-"));
try {
  // Materialize the modules so import.meta.url stays inside the consumer, not Bazel's symlink targets.
  const library = "libpulsebeam_agent_native.so";
  for (const file of ["node-runtime.js", "tests/generated_contract.js", "node_assets/index.js", "node_assets/" + library]) {
    const target = join(temporary, "contract", file);
    mkdirSync(dirname(target), { recursive: true });
    copyFileSync(resolve(here, "../contract_runtime", file), target);
  }
  writeFileSync(join(temporary, "package.json"), '{"private":true,"type":"module"}\n');
  symlinkSync(resolve(here, "../node_modules"), join(temporary, "node_modules"), "dir");
  // Keep the copied library two levels below its declared solib runtime root.
  for (const name of readdirSync(runfiles).filter((name) => name.startsWith("_solib_"))) {
    symlinkSync(join(runfiles, name), join(temporary, name), "dir");
  }
  const adapter = join(temporary, "contract/node-runtime.js");
  const { default: runtime } = await import(pathToFileURL(adapter).href);
  const locate = crateName => runtime.resolveLibPath({ crateName, callerUrl: import.meta.url });
  assert.throws(() => locate("pulsebeam_agent_web"), /Unknown PulseBeam binding namespace/);
  assert.throws(() => locate("pulsebeam_agent_core"), /pulsebeam_agent_native/);
  symlinkSync(join(temporary, "contract/node_assets", library), join(dirname(adapter), library));
  for (const namespace of ["pulsebeam_agent_core", "pulsebeam_agent_native"]) {
    assert.equal(locate(namespace), join(dirname(adapter), library));
  }
  await import(pathToFileURL(join(temporary, "contract/tests/generated_contract.js")).href);
} finally {
  rmSync(temporary, { recursive: true, force: true });
}
