import { dirname, resolve } from "node:path";
import { rollup } from "rollup";
import { dts } from "rollup-plugin-dts";
import esbuild from "../react/node_modules/esbuild/lib/main.js";

const generated = resolve("node-bindings");
await esbuild.build({
  entryPoints: [resolve(generated, "index.ts")],
  bundle: true,
  format: "esm",
  platform: "node",
  target: "node22",
  packages: "external",
  preserveSymlinks: true,
  outdir: "node-javascript",
  plugins: [{
    name: "pulsebeam-native-library",
    setup(build) {
      build.onResolve({ filter: /^@ubjs\/node$/ }, ({ importer }) => {
        const adapter = resolve("node-runtime.ts");
        if (importer === adapter) return { path: "@ubjs/node", external: true };
        if (dirname(importer) !== generated) throw new Error(`Unexpected addon import: ${importer}`);
        return { path: adapter };
      });
    },
  }],
});

const types = await rollup({
  input: "node-declarations/index.d.ts",
  external: ["@ubjs/core"],
  plugins: [dts()],
});
try {
  await types.write({ file: "node-javascript/index.d.ts", format: "es" });
} finally {
  await types.close();
}
