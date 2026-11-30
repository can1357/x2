// RUN: %tiers %s
// STDOUT: ok
// Large strings one minor collection keeps young once: held by WeakMap values, by array
// elements and by globals that later drop them, they stay intact while reachable.
const table = new WeakMap();
const keys = [];
const held = [];
let latest = "";
for (let i = 0; i < 40; i++) {
  const key = {};
  keys.push(key);
  table.set(key, ("v" + (i % 10)).repeat(1_000_000));
  held.push(("h" + (i % 10)).repeat(1_000_000));
  latest = ("g" + (i % 10)).repeat(1_500_000);
}
for (let i = 0; i < 40; i++) {
  const value = table.get(keys[i]);
  const kept = held[i];
  if (value.length !== 2_000_000 || value.slice(0, 2) !== "v" + (i % 10) || value.slice(-2) !== "v" + (i % 10)) {
    throw new Error(`WeakMap value ${i}`);
  }
  if (kept.length !== 2_000_000 || kept.slice(-2) !== "h" + (i % 10)) throw new Error(`array element ${i}`);
}
if (latest.length !== 3_000_000 || latest.slice(-2) !== "g9") throw new Error("global");
console.log("ok");
