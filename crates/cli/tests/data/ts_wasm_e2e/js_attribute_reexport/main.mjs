// RUN: %s

import { value, alias } from "./named.mjs";
import { value as visible } from "./star.mjs";
import { update } from "./state.py";
function read() { return [value, alias, visible].join(","); }
// STDOUT: 3,3,3
console.log(read());
update();
// STDOUT: 7,7,
console.log(read());
