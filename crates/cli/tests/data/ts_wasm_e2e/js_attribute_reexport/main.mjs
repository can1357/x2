// RUN: %s
// STDOUT: main.out

import { value, alias } from "./named.mjs";
import { value as visible } from "./star.mjs";
import { update } from "./state.py";
function read() { return [value, alias, visible].join(","); }
console.log(read());
update();
console.log(read());
