// RUN: %tiers %s
// STDOUT-FILE: jit_inlined_natives.js.out
// Natives with trace bodies called inside inlined closures: timers, `new Map/Set/Proxy`,
// object literals with accessors, Promise statics and resolving functions. Each loop turns
// its quiet shape into one that must run guest code (or throw) midway.
const N = 600;
const log = [];
const out = (...parts) => console.log(parts.join(" "));
const noop = () => {};
const finals = [];

// Timers: armed and cleared in closures; cleared twice, by id, with a `valueOf` delay,
// a non-callable callback, extra arguments, and from inside the callback.
{
  let fired = 0, cleared = 0, valueOfCalls = 0, threw = 0;
  const run = (i) => {
    let timer;
    const delay = i % 150 === 149 ? { valueOf() { valueOfCalls++; return 5000; } } : 5000;
    const arm = () => { timer = setTimeout(noop, delay); };
    const clear = () => { if (timer === undefined) return; clearTimeout(timer); cleared++; if (i % 7 === 0) clearTimeout(timer); timer = undefined; };
    arm();
    if (i % 100 === 99) { try { setTimeout(i % 200 === 99 ? 12 : undefined, 1); } catch (e) { threw += e instanceof TypeError ? 1 : 100; } }
    clear();
    clear();
    return timer;
  };
  let undef = 0;
  for (let i = 0; i < N; i++) if (run(i) === undefined) undef++;
  out("timers", undef, cleared, valueOfCalls, threw);
  const kept = [];
  for (let i = 0; i < N; i++) {
    const make = () => setTimeout((a, b) => { fired++; log.push(`fire ${i} ${a} ${b}`); }, 1, "x", i);
    const t = i % 200 === 0 ? make() : setTimeout(noop, 1);
    if (i % 200 !== 0) clearTimeout(t); else kept.push(t);
    if (i === 400) clearTimeout(Number(t));
  }
  const self = setTimeout(() => { clearTimeout(self); clearTimeout(self); log.push(`self ${self.hasRef()}`); }, 2);
  const interval = setInterval(() => { log.push("tick"); clearInterval(interval); clearInterval(interval); }, 1);
  const unref = setTimeout(noop, 1).unref();
  out("handles", kept.length, typeof kept[0].refresh, unref.hasRef(), kept[0].hasRef(), kept[0].refresh() === kept[0]);
  finals.push(() => {
    for (const t of kept) clearTimeout(t);
    clearTimeout(undefined); clearTimeout(null); clearTimeout({}); clearTimeout("7"); clearTimeout(-1);
    out("after", fired, log.join("|"));
  });
}

// Collections and proxies from fresh arrays; the iterator protocol is replaced midway.
{
  class Tagged extends Set { get tag() { return `t${this.size}`; } }
  const key = {};
  const handler = { get(t, k) { return k === "seen" ? 7 : Reflect.get(t, k); }, has() { return true; } };
  const originalIterator = Array.prototype[Symbol.iterator];
  let sum = 0, text = "", proxied = 0, errors = 0;
  const build = (i, Ctor) => {
    const set = new Ctor([i & 3, key, i & 3, undefined]);
    const map = new Map(i % 97 === 96 ? [[1, 2], { 0: "k", 1: "v" }] : [[key, i], ["a", 1]]);
    const holes = new Set(i % 50 === 49 ? [1, , 3] : [1]);
    return () => {
      const p = new Proxy(set, handler);
      proxied += p.seen + ("x" in p ? 1 : 0);
      return set.size * 100 + map.size * 10 + holes.size + (map.has("k") ? 1000 : 0);
    };
  };
  for (let i = 0; i < N; i++) {
    if (i === 300) Array.prototype[Symbol.iterator] = function* () { yield ["over", 1]; yield [i, i]; };
    if (i === 330) Array.prototype[Symbol.iterator] = originalIterator;
    const Ctor = i % 120 === 119 ? Tagged : Set;
    try { sum += build(i, Ctor)(); } catch (e) { errors++; text += `${i}:${e.constructor.name};`; }
    if (i % 140 === 139) { try { new Proxy(1, handler); } catch (e) { errors++; } try { new Map([1]); } catch (e) { errors++; } }
  }
  out("collections", sum, proxied, errors, text.length);
  const tagged = new Tagged([1, 2]);
  out("subclass", [...tagged].join(","), tagged.tag, tagged instanceof Set, new Map([[1, 2]]).get(1), new Set("ab").size, new Set(new Set([1, 2])).size);
}

// Object literals with accessors.
{
  let total = 0;
  const make = (i) => ({ plain: i, get twice() { return this.plain * 2; }, set twice(v) { this.plain = v; }, get [`k${i & 1}`]() { return 1; } });
  for (let i = 0; i < N; i++) {
    const wrap = () => make(i);
    const o = wrap();
    if (i % 5 === 0) o.twice = 1;
    total += o.twice + (o.k0 ?? 0) + Object.keys(o).length;
  }
  out("accessors", total, JSON.stringify(Object.getOwnPropertyDescriptor(make(3), "twice").enumerable));
}

// Promise statics and resolving functions: thenables, subclasses, non-promises, a patched
// `then`, own `then`, an empty iterable, self-resolution.
{
  class Sub extends Promise {}
  const order = [];
  let thenReads = 0, thenCalls = 0;
  const pending = new Promise(noop);
  const round = (i) => {
    const { promise, resolve, reject } = Promise.withResolvers();
    const release = () => { resolve(i % 90 === 89 ? { get then() { thenReads++; return (ok) => ok(`thenable ${i}`); } } : i); };
    const fail = () => { reject(new Error(`no ${i}`)); };
    if (i % 110 === 109) fail(); else release();
    release();
    fail();
    const own = Promise.resolve(i);
    if (i % 130 === 129) own.then = (ok) => ok("own then");
    const items = i % 70 === 69 ? [pending, { then(ok) { ok(`race thenable ${i}`); } }] : i % 80 === 79 ? [pending, i] : [pending, promise, own];
    const raced = (i % 160 === 159 ? Sub : Promise).race(items);
    const same = Promise.resolve(promise) === promise;
    const sub = i % 160 === 159 ? raced instanceof Sub && Sub.resolve(1) instanceof Sub && Sub.withResolvers().promise instanceof Sub : true;
    raced.then((v) => { if (i % 10 === 9 || typeof v !== "number") order.push(`${i}=${v}`); }, (e) => order.push(`${i}!${e.message}`));
    return same && sub;
  };
  let ok = 0;
  for (let i = 0; i < N; i++) {
    if (i === 450) { const then = Promise.prototype.then; Promise.prototype.then = function (a, b) { thenCalls++; return then.call(this, a, b); }; }
    if (round(i)) ok++;
  }
  const self = Promise.withResolvers();
  self.resolve(self.promise);
  self.promise.catch((e) => order.push(`self ${e.constructor.name}`));
  Promise.race([]).then(() => order.push("never"));
  Promise.race(new Set([1, 2])).then((v) => order.push(`set ${v}`));
  Promise.race(5).catch((e) => order.push(`iter ${e.constructor.name}`));
  finals.push(() => out("promises", ok, thenReads, thenCalls, order.length, order.slice(0, 12).join(" "), order.slice(-8).join(" ")));
}

// Small tables: the first insertions of fresh collections, spreads of plain and patched
// collections, growth past the inline entries, queue-like deletion, compaction and `clear`.
{
  const key = {};
  const setIterator = Set.prototype[Symbol.iterator];
  let total = 0, text = "";
  const fresh = (i) => {
    const turns = new Map();
    const seen = new Set();
    const fill = () => { turns.set(key, i); turns.set(i & 3, key); seen.add(i & 1); seen.add(key); seen.add(i & 1); };
    fill();
    const spread = () => [...new Set([undefined, key, i & 7, undefined])].filter((v) => v !== undefined);
    const pairs = () => [...turns].length + [...seen.values()].length + [...turns.keys()].length;
    return spread().length * 100 + pairs() * 10 + turns.size + seen.size;
  };
  for (let i = 0; i < N; i++) {
    if (i === 250) Set.prototype[Symbol.iterator] = function* () { yield "patched"; };
    if (i === 280) Set.prototype[Symbol.iterator] = setIterator;
    total += fresh(i);
    if (i % 200 === 199) {
      const own = new Set([1, 2, 3]);
      own[Symbol.iterator] = function* () { yield* ["own", i]; };
      text += [...own].join("/") + ";";
    }
  }
  out("small", total, text);
  const queue = new Set(), index = new Map(), items = Array.from({ length: 5000 }, (_, i) => ({ i }));
  let checks = 0;
  for (let round = 0; round < 3; round++) {
    for (const item of items) { queue.add(item); index.set(item, item.i); index.set(item.i, item); }
    for (let i = 0; i < items.length; i += 2) { queue.delete(items[i]); index.delete(i); }
    let live = 0;
    for (const item of queue) { live += item.i & 1; if (item.i === 2501) queue.delete(items[2503]); }
    checks += live + queue.size + index.size + (index.get(items[4999]) ?? -1) + [...index.keys()].filter((k) => typeof k === "number").length;
    for (let i = 1; i < items.length; i += 2) queue.delete(items[i]);
    checks += queue.size;
    if (round === 1) index.clear(); else for (const k of [...index.keys()]) index.delete(k);
    checks += index.size;
    for (let grow = 0; grow < 5; grow++) { queue.add(grow); index.set(grow, grow); }
    checks += [...queue].join("").length + [...index].length;
    queue.clear(); index.clear();
    queue.add("a"); index.set("a", 1);
    checks += queue.size + index.size + (queue.has("a") ? 1 : 0);
    queue.clear(); index.clear();
  }
  out("tables", checks);
  const growing = new Map();
  for (let i = 0; i < 40; i++) { growing.set(i, i); if (i === 3 || i === 4 || i === 15 || i === 16) text = [...growing.keys()].join(","); }
  for (let i = 0; i < 37; i++) growing.delete(i);
  out("grow", growing.size, [...growing].join("|"), text.length);
}

// Promise statics called on other receivers through the same sites.
{
  class Sub extends Promise {}
  const seen = [];
  const call = (ctor, v) => { try { const p = ctor.resolve(v); return p instanceof Sub ? "sub" : p instanceof Promise ? "promise" : typeof p; } catch (e) { return e instanceof TypeError ? "TypeError" : "other"; } };
  const fake = { resolve: Promise.resolve, race: Promise.race, withResolvers: Promise.withResolvers };
  for (let i = 0; i < N; i++) {
    const ctor = i % 190 === 189 ? Sub : i % 210 === 209 ? fake : Promise;
    const kind = call(ctor, i);
    if (kind !== "promise") seen.push(`${i}:${kind}`);
    if (i % 230 === 229) {
      try { fake.withResolvers(); } catch (e) { seen.push(`w:${e instanceof TypeError}`); }
      try { fake.race([1]); } catch (e) { seen.push(`r:${e instanceof TypeError}`); }
      try { Promise.resolve.call(undefined, 1); } catch (e) { seen.push(`u:${e instanceof TypeError}`); }
      seen.push(Sub.withResolvers().promise instanceof Sub, Sub.race([]) instanceof Sub);
    }
  }
  out("statics", seen.join(" "));
}

setTimeout(() => { for (const final of finals) final(); }, 40);
