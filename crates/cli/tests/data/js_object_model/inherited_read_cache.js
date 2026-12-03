// RUN: --jit=off --baseline=off %s
// RUN: --baseline=always %s
// RUN: --jit=on --jit-hotloop=4 %s
// RUN: --jit=on --jit-hotloop=4 --gc-stress %s
// STDOUT-FILE: inherited_read_cache.out
// Hot reads through `Object.create(holder)` of data and accessor members the holder has:
// fresh receivers at every read, and every change of the receiver, the link or the holder
// that must show at the very next read of a trained site.
const lines = [];
const note = (label, value) => lines.push(`${label}: ${value}`);

function holder(i) {
  let hidden = i * 10;
  return {
    ui: "holder-ui" + i,
    memory: i,
    get model() { return hidden; },
    get self() { return this; },
    get viaThis() { return this.memory * 2; },
    set model(value) { hidden = value; },
    method() { return this.memory + 1; },
    get thrower() { if (this.memory === 3) throw new RangeError("three"); return "ok"; },
  };
}
function scoped(ctx, i) {
  const object = Object.create(ctx);
  Object.defineProperty(object, "ui", { value: "own-ui" + i, enumerable: true, configurable: true });
  return object;
}

const readUi = object => object.ui;
const readMemory = object => object.memory;
const readModel = object => object.model;
const readViaThis = object => object.viaThis;
const readSelf = object => object.self;
const readAbsent = object => object.nothing;
const callMethod = object => object.method();
const readThrower = object => object.thrower;
const safe = (read, object) => { try { const value = read(object); return typeof value === "object" && value !== null ? "object" : String(value); } catch (error) { return `threw ${error.constructor.name}`; } };
const state = object => [readUi, readMemory, readModel, readViaThis, readAbsent, callMethod, readThrower].map(read => safe(read, object)).join(",")
  + ` self=${safe(o => readSelf(o) === o, object)}`;

const holders = [];
for (let i = 0; i < 6; i++) holders.push(holder(i));

// Fresh receivers at every read, bare and with an own described key.
let total = 0, selves = 0, thrown = 0;
for (let round = 0; round < 400; round++) {
  const ctx = holders[round % holders.length];
  const bare = Object.create(ctx);
  const own = scoped(ctx, round);
  total += readMemory(bare) + readMemory(own) + readModel(bare) + readModel(own) + readViaThis(bare) + readViaThis(own) + callMethod(own);
  total += readUi(bare).length + readUi(own).length;
  if (readSelf(bare) === bare && readSelf(own) === own) selves++;
  if (readAbsent(bare) !== undefined || readAbsent(own) !== undefined) total = NaN;
  try { readThrower(own); } catch (error) { thrown += error instanceof RangeError ? 1 : 1000; }
}
note("fresh receivers", `${total} ${selves} ${thrown}`);

// The receiver changes.
const ctx = holders[1];
const a = scoped(ctx, 1);
note("start", state(a));
a.memory = "own memory";
note("receiver gains data", state(a));
delete a.memory;
note("receiver loses it", state(a));
Object.defineProperty(a, "model", { get() { return "own getter " + this.ui; }, configurable: true });
note("receiver gains getter", state(a));
delete a.model;
a.model = 55;
note("assignment runs the inherited setter", `${state(a)} own=${Object.hasOwn(a, "model")} holder=${ctx.model}`);
Object.defineProperty(a, "viaThis", { value: "own data", configurable: true });
note("receiver shadows this-getter", state(a));
delete a.viaThis;
delete a.ui;
note("receiver emptied", `${state(a)} keys=${Object.keys(a).length}`);
Object.freeze(a);
note("receiver frozen", state(a));

// The link changes.
const b = scoped(holders[2], 2);
Object.setPrototypeOf(b, holders[4]);
note("other holder", state(b));
Object.setPrototypeOf(b, null);
note("no holder", state(b));
Object.setPrototypeOf(b, Object.create(holders[5]));
note("two levels", state(b));
Object.setPrototypeOf(b, new Proxy(holders[5], { get(target, key, receiver) { return key === "memory" ? "trapped" : Reflect.get(target, key, receiver); } }));
note("proxy holder", `${safe(readMemory, b)} ${safe(readModel, b)} ${safe(readViaThis, b)}`);
Object.setPrototypeOf(b, [1, 2]);
note("array holder", safe(readMemory, b));
Object.setPrototypeOf(b, function named() {});
note("function holder", safe(readMemory, b));

// The holder changes under live receivers.
const h = holders[0];
const c = scoped(h, 0), d = Object.create(h);
note("before", `${state(c)} | ${state(d)}`);
Object.defineProperty(h, "model", { value: "holder data", writable: true, configurable: true, enumerable: true });
note("holder getter->data", `${state(c)} | ${state(d)}`);
Object.defineProperty(h, "memory", { get() { return 40; }, configurable: true, enumerable: true });
note("holder data->getter", `${state(c)} | ${state(d)}`);
delete h.memory;
note("holder key deleted", `${state(c)} | ${state(d)}`);
h.memory = 7;
note("holder key re-added", `${state(c)} | ${state(d)}`);
Object.defineProperty(h, "viaThis", { get: () => "arrow getter", configurable: true });
note("holder arrow getter", `${state(c)} | ${state(d)}`);
Object.defineProperty(h, "self", { get: Object.prototype.valueOf, configurable: true });
note("holder native getter", `${state(c)} | ${state(d)}`);
Object.setPrototypeOf(h, { nothing: "from above", get model2() { return this.memory; } });
note("holder gets a prototype", `${state(c)} ${c.model2} | ${state(d)} ${d.model2}`);
Object.freeze(h);
note("holder frozen", `${state(c)} | ${state(d)}`);

// A holder without accessors, one that is itself made by Object.create, and globalThis.
const plain = { memory: 1, ui: "p", method() { return "plain " + this.memory; } };
const overPlain = Object.create(plain);
let plainTotal = 0;
for (let i = 0; i < 300; i++) { plainTotal += readMemory(Object.create(plain)); plain.memory = i & 3; }
note("plain holder", `${plainTotal} ${state(overPlain)}`);
const deep = Object.create(Object.create(holders[3]));
note("deep", `${safe(readMemory, deep)} ${safe(readModel, deep)} ${safe(readThrower, deep)}`);
globalThis.memory = "global memory";
note("global holder", `${safe(readMemory, Object.create(globalThis))} ${typeof safe(readUi, Object.create(globalThis))}`);
delete globalThis.memory;
note("global holder after delete", safe(readMemory, Object.create(globalThis)));

// Everything again through the trained sites.
let again = "";
for (let round = 0; round < 60; round++) {
  for (const object of [a, b, c, d, overPlain, deep, scoped(holders[4], round)]) {
    const text = state(object);
    if (round === 59) again += text.length + ";";
  }
}
note("again", again);
console.log(lines.join("\n"));
