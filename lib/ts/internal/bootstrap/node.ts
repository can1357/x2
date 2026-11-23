// internal:bootstrap/node — Node's globals over the JS globals: `process`, `Buffer` and
// `global`. The runtime loads it once it installed the language globals.

import process from "node:process";
import { Buffer } from "node:buffer";

/** A JS or Python value whose shape is only known at run time; x2 resolves every property access dynamically. */
// biome-ignore lint/suspicious/noExplicitAny: dynamic object-model boundary
type Dynamic = any;

const globals = globalThis as Dynamic;
globals.process = process;
globals.Buffer = Buffer;
globals.global = globalThis;
