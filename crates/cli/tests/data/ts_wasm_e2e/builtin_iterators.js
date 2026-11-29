// RUN: --jit=off --baseline=off %s
// RUN: --baseline=always %s
// RUN: --jit=on --jit-hotloop=3 %s
// STDOUT-FILE: builtin_iterators.out

const out = [];
const tag = (v) => Object.prototype.toString.call(v);
const m = new Map([[1, "a"], [2, "b"]]);
const keys = m.keys();
out.push(typeof keys.next, keys.next(), keys[Symbol.iterator]() === keys, tag(keys), tag(new Set().values()),
    tag([].keys()), tag(""[Symbol.iterator]()), tag(new Uint8Array(1).values()), tag(m), String(m.entries()));
const live = m.entries();
m.set(3, "c");
m.delete(2);
out.push([...live], live.next());
const late = m.keys();
out.push(late.next(), late.next(), late.next());
m.set(4, "d");
out.push(late.next());
const empty = new Map();
const pending = empty[Symbol.iterator]();
empty.set("k", "v");
out.push(pending.next(), [...new Set([1, 2, 2, 3]).entries()], Array.from(m), new Map(m.entries()).size);
const s = new Set([1]);
for (const v of s) if (v < 4) s.add(v + 1);
const visited = [];
const order = new Map([[1, 1], [2, 2], [3, 3]]);
for (const [k] of order) { visited.push(k); if (k === 1) { order.delete(2); order.set(4, 4); } }
out.push([...s], visited);
const arr = [10, 20];
const values = arr.values();
arr.push(30);
const ai = arr[Symbol.iterator]();
out.push([...values], ai.next(), ai[Symbol.iterator]() === ai, [...arr.keys()], Array.from(arr.entries()));
const si = "a\u{1F600}"[Symbol.iterator]();
out.push(si.next().value, si.next().value.length, si.next());
function* gen() { yield 1; yield 2; yield 3; }
const g = gen();
out.push(g.next(), g[Symbol.iterator]() === g, [...g]);
function args() {
    const it = arguments[Symbol.iterator]();
    const [first, ...rest] = arguments;
    return [it.next(), [...arguments], first, rest, Array.from(arguments)];
}
out.push(args(5, 6, 7));
const [x, y] = new Map([[7, 8], [9, 10]]).keys();
const typed = new Uint8Array([4, 5]).entries();
out.push(x, y, typed[Symbol.iterator]() === typed, [...typed], Math.max(...new Set([3, 9, 2])));
console.log(JSON.stringify(out));
