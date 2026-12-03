// RUN: --jit=off --baseline=off %s
// RUN: --baseline=always %s
// RUN: --jit=on --jit-hotloop=4 %s
// RUN: --jit=on --jit-hotloop=4 --gc-stress %s
// STDOUT-FILE: accessor_read_cache.out
// Hot reads of data and accessor properties of objects that have accessors, across every
// change that must retire what a read site learned: a getter redefined as data and back,
// deleted and re-added keys, a prototype change, freezing, getters that ignore `this`,
// use it, throw, or are closures made per object, proxies, and inherited getters.
const lines = [];
const note = (label, value) => lines.push(`${label}: ${value}`);

function make(i) {
  let hidden = i * 10;
  return {
    ui: i,
    mode: "m" + (i & 1),
    get model() { return hidden; },
    tools: [i],
    get self() { return this; },
    get doubled() { return this.ui * 2; },
    set model(value) { hidden = value; },
    last: i + 100,
  };
}

// One site per property kind, each seeing every receiver below.
const readData = object => object.ui;
const readLast = object => object.last;
const readPlainGetter = object => object.model;
const readThisGetter = object => object.doubled;
const readSelf = object => object.self;
const readMissing = object => object.absent;
function sweep(object, rounds) {
  let total = 0;
  for (let i = 0; i < rounds; i++) {
    total += readData(object) + readLast(object) + readPlainGetter(object) + readThisGetter(object);
    if (readSelf(object) !== object) total += 1e9;
    if (readMissing(object) !== undefined) total += 1e6;
  }
  return total;
}
const safe = (read, object) => { try { return String(read(object)); } catch (error) { return `threw ${error.message}`; } };
const state = object => [readData, readLast, readPlainGetter, readThisGetter, readMissing].map(read => safe(read, object)).join(",")
  + ` self=${safe(o => readSelf(o) === o, object)} keys=${Object.keys(object).join("")}`;

const objects = [];
for (let i = 0; i < 8; i++) objects.push(make(i));
let warm = 0;
for (const object of objects) warm += sweep(object, 200);
note("warm", warm);

// Redefine a getter as data, and back; each receiver changes on its own.
const a = objects[1];
Object.defineProperty(a, "model", { value: "data now", writable: true, enumerable: true, configurable: true });
note("getter->data", `${state(a)} | other ${state(objects[2])}`);
a.model = "assigned";
note("assigned data", state(a));
Object.defineProperty(a, "model", { get() { return "getter again"; }, enumerable: true, configurable: true });
note("data->getter", state(a));
Object.defineProperty(a, "ui", { get() { return this.last + 1; }, configurable: true });
note("data->this getter", state(a));
Object.defineProperty(a, "ui", { value: 77, configurable: true });
note("back to hidden data", `${state(a)} enumerable=${Object.prototype.propertyIsEnumerable.call(a, "ui")}`);

// Delete, re-add, and add keys.
const b = objects[2];
delete b.model;
note("deleted getter", state(b));
b.model = "plain";
note("re-added as data", `${state(b)} ${JSON.stringify(Object.getOwnPropertyDescriptor(b, "model"))}`);
delete b.ui;
note("deleted data", state(b));
b.ui = 5;
b.extra = 1;
note("re-added data", state(b));
delete b.doubled;
delete b.self;
note("no accessors left", `${state(b)} ${Object.keys(b).length}`);
Object.defineProperty(b, "doubled", { get() { return this.ui * 3; }, enumerable: true, configurable: true });
note("accessor returns", state(b));

// A setter-only accessor, a getter that throws, and one that mutates its own object.
const c = objects[3];
Object.defineProperty(c, "last", { set(value) {}, configurable: true });
note("setter only", state(c));
Object.defineProperty(c, "model", { get() { throw new RangeError("no model"); }, configurable: true });
note("throwing getter", state(c));
let throwing = 0;
for (let i = 0; i < 300; i++) { try { readPlainGetter(c); } catch (error) { throwing += error instanceof RangeError ? 1 : 100; } }
note("throws every time", throwing);
const d = objects[4];
let calls = 0;
Object.defineProperty(d, "model", { get() { calls++; if (calls === 150) delete this.model; return calls; }, configurable: true });
let seen = 0;
for (let i = 0; i < 300; i++) { const value = readPlainGetter(d); if (value !== undefined) seen = value; }
note("getter deleting itself", `${seen} ${calls} ${"model" in d}`);

// Prototype changes and inherited getters: `this` is the receiver, own data shadows.
const e = objects[5];
const child = Object.create(e);
note("inherited", `${state(child)} ${readSelf(child) === child}`);
child.ui = 50;
note("own shadows data", state(child));
Object.defineProperty(child, "model", { value: "own", configurable: true });
note("own shadows getter", state(child));
delete child.model;
note("shadow removed", state(child));
Object.setPrototypeOf(e, { absent: "from proto", get inheritedGetter() { return this.ui; } });
note("receiver got a prototype", `${state(e)} ${e.inheritedGetter} ${child.inheritedGetter}`);
Object.setPrototypeOf(e, null);
note("null prototype", state(e));
Object.setPrototypeOf(child, objects[6]);
note("child moved", state(child));

// Freezing keeps reads and refuses the rest.
const f = objects[6];
Object.freeze(f);
f.model = 123;
note("frozen", `${state(f)} ${Object.isFrozen(f)} ${(() => { "use strict"; try { f.ui = 1; return "stored"; } catch (error) { return error.constructor.name; } })()}`);
const g = objects[7];
Object.seal(g);
g.ui = "sealed write";
g.model = 9;
note("sealed", `${state(g)} ${Object.isSealed(g)}`);

// A proxy over such an object, with and without a trap.
const target = make(9);
const bare = new Proxy(target, {});
note("proxy", `${state(bare)} ${readSelf(bare) === bare}`);
const trapped = new Proxy(target, { get(t, key, receiver) { return key === "ui" ? "trapped" : Reflect.get(t, key, receiver); } });
note("proxy trap", `${state(trapped)} ${readSelf(trapped) === trapped}`);

// Getters that are one function shared by many objects, an arrow, and a bound function.
function sharedThis() { return this.ui + 1; }
function sharedPlain() { return "plain"; }
const kinds = [sharedThis, sharedPlain, () => "arrow", sharedThis.bind({ ui: 40 }), function (extra = 5) { return extra + this.ui; },
  function () { return arguments.length; }, function (...rest) { return rest.length; }, async function () { return 1; }, Math.random.bind(null).constructor === Function ? Object.prototype.valueOf : null];
for (let k = 0; k < kinds.length; k++) {
  const holders = [];
  for (let i = 0; i < 4; i++) {
    const holder = { ui: i, last: 0, doubled: 0 };
    Object.defineProperty(holder, "model", { get: kinds[k], enumerable: true, configurable: true });
    holders.push(holder);
  }
  let out = "";
  for (let i = 0; i < 120; i++) { const value = readPlainGetter(holders[i & 3]); if (i >= 116) out += (value instanceof Promise ? "promise" : value === holders[i & 3] ? "holder" : String(value)) + " "; }
  note(`getter kind ${k}`, out.trim());
}

// Everything again, hot: the sites have seen every layout above.
let again = 0;
for (let round = 0; round < 50; round++) {
  for (const object of [objects[0], a, b, e, f, g, child, bare]) {
    for (const read of [readData, readLast, readThisGetter, readMissing]) {
      const value = read(object);
      again += typeof value === "number" && value === value ? value : String(value).length;
    }
    again += String(safe(readPlainGetter, object)).length;
  }
}
note("again", again);
console.log(lines.join("\n"));
