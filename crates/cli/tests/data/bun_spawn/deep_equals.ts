// RUN: %tiers %s
// STDOUT-FILE: deep_equals.out
// ONLY: macos
// CWD: %t

import { deepEquals } from "bun";

const token = Symbol("key");
const a = { x: 1, [token]: [NaN, -0] };
console.log("keys", deepEquals(a, { [token]: [NaN, -0], x: 1 }, true), deepEquals(a, { x: 1, [token]: [NaN, 0] }), deepEquals(a, { x: 1, [Symbol("key")]: [NaN, -0] }));
console.log("missing", deepEquals({ x: 1 }, { y: undefined, x: 1 }), deepEquals({ x: 1 }, { y: undefined, x: 1 }, true));
console.log("holes", deepEquals([, 1], [undefined, 1]), deepEquals([, 1], [undefined, 1], true), deepEquals([1], [1, , undefined]), deepEquals([1], [1, , 2]));

// Hidden data symbols are not enumerated, but a loose lookup of the other
// side's enumerable symbol still finds one. Bun's two directions differ.
const hidden = Object.defineProperty({ v: 1 }, token, { value: 2 });
const visible = { v: 1, [token]: 2 };
if (!deepEquals(hidden, { v: 1 }, true) || deepEquals(hidden, visible)
    || !deepEquals(visible, hidden) || deepEquals(visible, hidden, true)) {
    throw new Error("hidden symbol enumeration");
}

const left = { next: null }, right = { next: null };
left.next = left;
right.next = right;
console.log("cycles", deepEquals([left, left], [right, right], true), deepEquals(left, { next: right }), deepEquals({ next: right }, left));
const leaf = { n: 7 };
console.log("aliases", deepEquals([leaf, leaf], [{ n: 7 }, { n: 7 }]));

const key = { tag: 1 };
const map = new Map([[key, [7]]]);
console.log("maps", deepEquals(map, new Map([[{ tag: 1 }, [7]]])), deepEquals(map, new Map([[{ tag: 1 }, [8]]])));
console.log("sets", deepEquals(new Set([key, 1]), new Set([1, { tag: 1 }])), deepEquals(new Set([{}]), new Set([[]])));
console.log("slots", deepEquals(new Date(NaN), new Date(NaN)), deepEquals(new RegExp("x", "ig"), /x/gi), deepEquals(new RegExp(""), /(?:)/));

const bytes = new Uint8Array([99, 1, 2, 3]);
const slice = bytes.subarray(1, 3);
console.log("views", deepEquals(slice, new Uint8Array([1, 2])), deepEquals(slice, new Uint8Array([2, 3])), deepEquals(slice, new Int8Array([1, 2])));
const pos = new Float64Array([0]), neg = new Float64Array([-0]);
console.log("float", deepEquals(pos, neg), deepEquals(pos, neg, true), deepEquals(new Float32Array([NaN]), new Float32Array([NaN])));
Object.defineProperty(slice, "extra", { value: 42, enumerable: true });
console.log("expandos", deepEquals(slice, new Uint8Array([1, 2])), deepEquals(slice, new Uint8Array([1, 2]), true));

const shadowed = new Uint8Array([3]);
Object.defineProperty(shadowed, "buffer", { get() { throw new Error("not a byte read"); } });
console.log("shadowed", deepEquals(shadowed, new Uint8Array([3]), true));

let reads = 0;
const dynamic = { get x() { reads++; return 7; } };
console.log("getter", deepEquals([leaf, dynamic], [{ n: 7 }, { x: 7 }]), reads);
const back = { get x() { return [back]; } }, loop = { x: [] };
loop.x.push(loop);
console.log("reentry", deepEquals(back, loop), deepEquals([dynamic, new RegExp("")], [{ x: 7 }, /(?:)/]));

const target = { values: [0] }, changing = { values: [0] };
let matches = 0, getterReads = 0;
for (let i = 0; i < 256; i++) {
    changing.values[0] = i % 2;
    if (i === 128) Object.defineProperty(changing, "values", { get() { getterReads++; return [0]; } });
    if (deepEquals(target, changing)) matches++;
}
console.log("mutation", matches, getterReads);
try {
    Bun.deepEquals({ get x() { throw new Error("read"); } }, { x: 0 });
} catch (error) {
    console.log("threw", error.message);
}
