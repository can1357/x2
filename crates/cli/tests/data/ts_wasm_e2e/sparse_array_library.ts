// RUN: --jit=off --baseline=off --gc-verify %s gc-workload
// RUN: --jit=off --baseline=always %s
// RUN: --jit=on --jit-hotloop=4 %s
// STDOUT: sparse_array_library.out

import { set_threshold as $__x2_gc } from "py:gc";
if (process.argv[2] === "gc-workload") $__x2_gc(1);

function check(cond, label) {
    if (!cond) { throw new Error("check failed: " + label); }
}

const a = new Array(5);
a[2] = undefined;
a[4] = 3;
check(a.includes(undefined) && a.indexOf(undefined) === 2 && a.lastIndexOf(undefined) === 2, "search");
Array.prototype[1] = 7;
const copied = a.slice();
const combined = a.concat(a);
const flat = [a].flat();
const fm = a.flatMap((x) => [, x]);
check(a.at(1) === 7 && a.indexOf(7) === 1 && a.join("/") === "/7///3", "inherited read");
check(flat.join() === "7,,3" && fm.join() === "7,,3", "flatten ignores holes");
check(JSON.stringify(a) === "[null,7,null,null,3]", "inherited JSON element");
delete Array.prototype[1];
check(copied.length === 5 && !(0 in copied) && copied[1] === 7 && (2 in copied) && !(3 in copied), "slice");
check(combined.length === 10 && !(5 in combined) && combined[6] === 7 && (7 in combined), "concat");
const overlap = [1, , undefined, 4];
overlap.copyWithin(1, 0, 3);
check(overlap[1] === 1 && !(2 in overlap) && (3 in overlap) && overlap[3] === undefined, "overlapping copy");

const moving = [, 2, , 4];
Array.prototype[0] = 8;
moving.reverse();
check(moving.pop() === 8, "reverse copies inherited first");
delete Array.prototype[0];
const removed = moving.splice(0, 2, 9);
check(removed.length === 2 && removed[0] === 4 && !(1 in removed), "removed holes");
check(moving.join() === "9,2", "splice shifts present elements");
const shifted = [, , 3];
Array.prototype[1] = 6;
check(shifted.shift() === undefined && shifted[0] === 6, "shift reads inherited");
delete shifted[1];
shifted.unshift(4);
delete Array.prototype[1];
check(shifted.length === 3 && shifted.join() === "4,6,6", "unshift moves inherited value");
const fill = new Array(3);
fill.fill(undefined, 1, 2);
check(!(0 in fill) && (1 in fill) && !(2 in fill), "fill creates own undefined");
const sorted = [, 3, undefined, , 1];
sorted.sort((x, y) => { sorted[5] = 8; return x - y; });
check(sorted.length === 6 && sorted[0] === 1 && sorted[1] === 3 && (2 in sorted)
      && sorted[2] === undefined && !(3 in sorted) && !(4 in sorted) && sorted[5] === 8, "sort writeback");

const source = [1, , 3];
const iter = source.entries();
check(iter.next().value.join() === "0,1", "first entry");
Array.prototype[1] = 9;
check(iter.next().value.join() === "1,9", "live inherited entry");
source.length = 2;
check(iter.next().done, "truncated iterator");
source.push(5);
check(iter.next().done, "done is sticky");
const from = Array.from(source, (x, i) => { if (i === 0) source[2] = 6; return x; });
delete Array.prototype[1];
check(from.join() === "1,9,6" && (1 in from), "Array.from live map");
const live = [1, 2, 3];
check(JSON.stringify(live, (key, v) => {
    if (key === "0") { delete live[1]; live[2] = 8; live[3] = 4; }
    return v;
}) === "[1,null,8]", "JSON captures length, not values");
const revived = JSON.parse("[1,2,3]", (k, v) => k === "1" ? undefined : v);
check(revived.length === 3 && !(1 in revived), "reviver deletes index");
console.log("sparse array library ok");
