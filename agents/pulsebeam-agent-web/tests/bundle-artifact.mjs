import esbuild from "../../react/node_modules/esbuild/lib/main.js";

await esbuild.build({
  stdin: {
    contents: `export * from "./package/dist/index.js";
export { attachMedia } from "./package/dist/internal/react.js";`,
    resolveDir: process.cwd(),
  },
  bundle: true,
  platform: "browser",
  format: "esm",
  outfile: "node-sdk.mjs",
});
