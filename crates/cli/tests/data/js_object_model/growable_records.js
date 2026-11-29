// RUN: %tiers %s
// RUN: %tiers --gc-verify %s
// STDOUT: ok

import { deserialize, serialize } from "internal:serialize";

function check(actual, expected) {
    if (actual !== expected) throw new Error(`got ${actual}, expected ${expected}`);
}

function make(n) {
    const row = { provider: 1 };
    for (let i = 0; i < n; i++) row[`k${i}`] = { value: i };
    return row;
}

const wide = make(25);
const spread = { ...wide };
const assigned = Object.assign({}, wide);
const tail = wide.k24;
const rows = [wide, spread, assigned];
function read(row, key, value) {
    row.provider = value;
    row[key] = value * 2;
    return row.provider + row[key] + (row.kind ?? 0);
}
for (let i = 0; i < 500; i++) check(read(rows[i % 3], "k24", i), i * 3);
check(tail.value, 24);

const tag = Symbol("tag");
Object.defineProperty(wide, tag, { value: { token: 4 }, configurable: true });
check(wide[tag].token, 4);
check(Reflect.ownKeys(wide).at(-1), tag);
check(Object.getOwnPropertySymbols({ ...wide }).length, 0);
check(Reflect.deleteProperty(wide, tag), true);

// Remove a middle key and append it under the same name through the old read sites.
const keys = Object.keys(spread);
const value = spread.k3;
delete spread.k3;
check(spread.k3, undefined);
spread.k3 = value;
spread["10"] = 10;
spread["2"] = 2;
spread[tag] = 5;
check(Reflect.ownKeys(spread).slice(0, 2).join(","), "2,10");
check(Object.keys(spread).slice(2).join(","), keys.filter(k => k !== "k3").concat("k3").join(","));
check(Reflect.ownKeys(spread).at(-1), tag);
check(spread.k3, value);

// Source accessors still run in own-key order, and assign (but not spread) calls setters.
const seen = [];
const source = { ...wide, get after() { seen.push("get"); return 7; } };
Object.defineProperty(source, "2", { enumerable: true, get() { seen.push("index"); return 2; } });
Object.defineProperty(Object.prototype, "after", { configurable: true, set(v) { seen.push(v); } });
try {
    check({ ...source }.after, 7);
    check(Object.hasOwn(Object.assign({}, source), "after"), false);
} finally {
    delete Object.prototype.after;
}
check(seen.join(","), "index,get,index,get,7");

// A compact clone registers identity before filling nested fields, even for cycles.
assigned.self = assigned;
const clone = structuredClone(assigned);
check(clone.self, clone);
check(clone.k1.value, 1);
check(clone.k1 === assigned.k1, false);
const decoded = deserialize(serialize(assigned));
check(decoded.self, decoded);
check(decoded.k1.value, 1);
check(Object.keys(decoded).join(","), Object.keys(assigned).join(","));
const json = JSON.parse(JSON.stringify(wide));
check(json.k2.value, 2);
check(Object.keys(json).join(","), Object.keys(wide).join(","));

const large = make(128);
Object.preventExtensions(large);
check(Reflect.set(large, "new", 1), false);
check(Reflect.deleteProperty(large, "k48"), true);
check(Reflect.set(large, "k48", 1), false);
check(large.k127.value, 127);
Object.freeze(wide);
check(Reflect.set(wide, "provider", 0), false);
check(Reflect.deleteProperty(wide, "provider"), false);
const noProto = Object.assign(Object.create(null), assigned);
check(Object.getPrototypeOf(noProto), null);
check(noProto.k0.value, 0);
console.log("ok");
