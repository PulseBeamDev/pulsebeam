import { readFileSync } from "node:fs";
import { basename, dirname, resolve } from "node:path";
import esbuild from "../react/node_modules/esbuild/lib/main.js";

const { exports } = JSON.parse(readFileSync("package.json", "utf8"));
const generated = resolve("node-bindings");
await esbuild.build({
  entryPoints: Object.values(exports).map(entry => resolve(generated, basename(entry.import, ".js") + ".ts")),
  bundle: true,
  splitting: true,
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
