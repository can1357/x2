// RUN: %s
// STDOUT: plain.out
// ENV: X2_CODE_CACHE=0
// UNSET: NODE_ENV
import { strict } from "./strict.js";
export const view = (name) => <b title={name}>{name.toUpperCase()}</b>;
console.log(JSON.stringify(view("js")), strict);
