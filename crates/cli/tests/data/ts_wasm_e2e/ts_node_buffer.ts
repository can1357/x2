// RUN: %s

import { Buffer } from "node:buffer";
const b = Buffer.from("6c7079", "hex");
const view = b.slice(1);
if (!Buffer.isBuffer(view)) throw new Error("slice lost the Buffer class");
view[0] = 97;
const output = Buffer.alloc(4);
if (output.write("😀x") !== 4) throw new Error("UTF-8 code point split");
// STDOUT: lay
console.log(b.toString());
// STDOUT: f09f9880
console.log(output.toString("hex"));
