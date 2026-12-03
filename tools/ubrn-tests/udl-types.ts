import { Choice, Record } from "./enum_defaults.js";

const choice: Choice = "default-variant";
const defaultCase: "default-variant" = Choice.DefaultVariant;
const record: Record = Record.create();
const overridden: Record = Record.create({ choice: "packet-ready" });

// @ts-expect-error UDL metadata spelling is not the TypeScript value.
const rustName: Choice = "DefaultVariant";
// @ts-expect-error The factory preserves the literal enum union.
Record.create({ choice: "typo" });
