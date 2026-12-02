// RUN: %tiers --jit-hotloop=3 --deopt-stress --gc-verify %s
// RUN: %tiers --jit-hotloop=3 %s
// STDOUT: survived
"use strict";

function overwrite(array, count, value) {
  for (let i = 0; i < count; i++) array[i & 31] = value;
}

const array = new Array(128);
for (let i = 0; i < 96; i++) array[i] = 0;
overwrite(array, 96, 1);
if (Object.hasOwn(array, 120)) throw new Error("some holes must remain at recording");
for (let i = 96; i < 128; i++) array[i] = 0;
overwrite(array, 96, 2);
if (array[11] !== 2 || !Object.hasOwn(array, 127)) throw new Error("dense continuation");

array.note = "named";
Array.prototype[11] = -1;
overwrite(array, 32, 3);
if (array[11] !== 3 || array.note !== "named") throw new Error("own index shadows prototype");
delete array[11];
if (array[11] !== -1 || Object.hasOwn(array, 11)) throw new Error("hole reads prototype");
overwrite(array, 32, 5);
if (array[11] !== 5 || !Object.hasOwn(array, 11) || Array.prototype[11] !== -1) {
  throw new Error("hole store creates an own index");
}
delete Array.prototype[11];
array.length = 8;
overwrite(array, 32, 7);
if (array.length !== 32 || array[11] !== 7 || array[31] !== 7) throw new Error("length and growth");

Object.freeze(array);
let threw = false;
try { overwrite(array, 32, 9); } catch (error) { threw = error instanceof TypeError; }
if (!threw || array[0] !== 7 || array[31] !== 7) throw new Error("frozen indices");
console.log("survived");
