import * as bindings from "./node-bindings/index.js";
import { publicClass } from "./handles.js";

export type Agent = bindings.Agent;
export const Agent: typeof bindings.Agent = publicClass(bindings.Agent);
export * from "./node-bindings/index.js";
