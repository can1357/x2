// RUN: %tiers %s
// RUN: --jit=on --baseline=on %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 --deopt-stress %s
// RUN: --jit=on --baseline=always --jit-hotloop=3 %s
// STDOUT-FILE: js_array_iteration_validity.out
// Default array iteration patched and restored mid-loop: every consumer (destructuring,
// spread, for-of, new Set/Map, Promise.race/all, Array.from) must see each change at once.
const ArrayIteratorPrototype = Object.getPrototypeOf([][Symbol.iterator]());
const IteratorPrototype = Object.getPrototypeOf(ArrayIteratorPrototype);
const originalIterator = Array.prototype[Symbol.iterator];
const originalNext = ArrayIteratorPrototype.next;
const log = [];
let calls = 0;

function consume(arr) {
  const [a, b] = arr;
  let sum = 0;
  for (const v of arr) sum += v;
  const s = new Set(arr);
  let m;
  try { m = new Map([arr, [3, 4]]).size; } catch (e) { m = "threw"; }
  const spread = [...arr];
  const from = Array.from(arr);
  Promise.race(arr);
  Promise.all(arr);
  return `${a},${b},${sum},${s.size},${m},${spread.length},${from.length}`;
}

function run(name, patch, restore) {
  const seen = new Map();
  calls = 0;
  for (let i = 0; i < 240; i++) {
    if (i === 100) patch();
    if (i === 180) restore();
    const r = consume([1, 2]);
    const first = seen.get(r);
    if (first === undefined) seen.set(r, [i, 1]); else first[1]++;
  }
  log.push(`${name}: ${[...seen].map(([k, [i, n]]) => `${k}@${i}x${n}`).join(" | ")} calls=${calls}`);
}

run("baseline", () => {}, () => {});
run("Array.prototype[@@iterator] replaced",
  () => { Array.prototype[Symbol.iterator] = function () { calls++; return originalIterator.call([7, 8, 9]); }; },
  () => { Array.prototype[Symbol.iterator] = originalIterator; });
run("Array.prototype[@@iterator] defined as accessor",
  () => { Object.defineProperty(Array.prototype, Symbol.iterator, { get() { calls++; return originalIterator; }, configurable: true }); },
  () => { Object.defineProperty(Array.prototype, Symbol.iterator, { value: originalIterator, writable: true, configurable: true }); });
run("next overwritten",
  () => { ArrayIteratorPrototype.next = function () { calls++; const r = originalNext.call(this); if (!r.done) r.value *= 10; return r; }; },
  () => { ArrayIteratorPrototype.next = originalNext; });
run("next defined as accessor",
  () => { Object.defineProperty(ArrayIteratorPrototype, "next", { get() { calls++; return originalNext; }, configurable: true }); },
  () => { Object.defineProperty(ArrayIteratorPrototype, "next", { value: originalNext, writable: true, configurable: true }); });
run("next deleted and inherited",
  () => { delete ArrayIteratorPrototype.next; IteratorPrototype.next = function () { calls++; return { done: true, value: undefined }; }; },
  () => { delete IteratorPrototype.next; ArrayIteratorPrototype.next = originalNext; });
run("return on the array iterator prototype",
  () => { ArrayIteratorPrototype.return = function () { calls++; return {}; }; },
  () => { delete ArrayIteratorPrototype.return; });
run("return on %IteratorPrototype%",
  () => { IteratorPrototype.return = function () { calls++; return {}; }; },
  () => { delete IteratorPrototype.return; });
run("return on Object.prototype",
  () => { Object.defineProperty(Object.prototype, "return", { value() { calls++; return {}; }, configurable: true, writable: true }); },
  () => { delete Object.prototype.return; });
const stand = { next() { calls++; return { done: true, value: undefined }; }, return() { calls++; return {}; } };
run("array iterator prototype reparented",
  () => { Object.setPrototypeOf(ArrayIteratorPrototype, { return() { calls++; return {}; } }); },
  () => { Object.setPrototypeOf(ArrayIteratorPrototype, IteratorPrototype); });
run("%IteratorPrototype% reparented",
  () => { Object.setPrototypeOf(IteratorPrototype, stand); },
  () => { Object.setPrototypeOf(IteratorPrototype, Object.prototype); });
run("unrelated keys on the chain",
  () => { Object.prototype.zzz = 1; IteratorPrototype.yyy = 2; ArrayIteratorPrototype.xxx = 3; },
  () => { delete Object.prototype.zzz; delete IteratorPrototype.yyy; delete ArrayIteratorPrototype.xxx; });

// A per-instance override, a hole and an own property take the general path alone.
{
  const seen = [];
  for (let i = 0; i < 240; i++) {
    const arr = [1, 2];
    if (i % 60 === 20) arr[Symbol.iterator] = function* () { calls++; yield 5; yield 6; yield 7; };
    if (i % 60 === 40) { arr.length = 3; arr[3] = 9; }
    if (i % 60 === 50) arr.extra = true;
    const s = new Set(arr);
    const [a, b, c] = arr;
    const r = `${s.size}:${[...arr].length}:${a},${b},${c}`;
    if (seen[seen.length - 1] !== r) seen.push(r);
  }
  log.push(`instances: ${seen.join(" | ")}`);
}

// A patch made while an iteration is in flight is seen by its next step.
{
  let n = 0;
  for (const v of [1, 2, 3, 4]) {
    n += v;
    if (v === 2) ArrayIteratorPrototype.next = function () { return { done: true, value: undefined }; };
  }
  ArrayIteratorPrototype.next = originalNext;
  const kept = [1, 2, 3][Symbol.iterator]();
  kept.next();
  ArrayIteratorPrototype.next = function () { return { done: false, value: "patched" }; };
  const [x] = kept;
  ArrayIteratorPrototype.next = originalNext;
  const [y] = kept;
  log.push(`in flight: ${n} ${x} ${y}`);
}
run("after everything", () => {}, () => {});
console.log(log.join("\n"));
