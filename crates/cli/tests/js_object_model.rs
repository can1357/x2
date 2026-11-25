//! The JS object model of class prototypes, class constructors, compiled functions and the
//! builtin constructors and prototypes: property descriptors, own-key order, redefinition,
//! deletion, integrity levels and `[[SetPrototypeOf]]`. Each script's expected output is
//! Bun 1.4.4's, recorded; every tier must print it exactly (the JIT ones under hot loops
//! that redefine what they read).

mod support;

use std::path::PathBuf;
use std::process::Command;

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

const TIERS: [&[&str]; 3] = [
    &["--jit=off", "--baseline=off"],
    &["--baseline=always"],
    &["--jit=on", "--jit-hotloop=4"],
];

/// Runs `script` in every tier and compares its output with Bun's.
fn check(label: &str, script: &str, expected: &str) {
    let dir = std::env::temp_dir().join(format!("x2_js_object_model_{label}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create the scratch directory");
    let scratch = Scratch(dir);
    let path = scratch.0.join(format!("{label}.js"));
    std::fs::write(&path, script).expect("write the script");
    for flags in TIERS {
        let output = Command::new(support::x2())
            .args(flags)
            .arg(&path)
            .current_dir(&scratch.0)
            .env("PYTHONHASHSEED", "0")
            .env("PYTHONDONTWRITEBYTECODE", "1")
            .output()
            .expect("run x2");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success() && stdout == expected,
            "x2 {flags:?} {label} ({:?})\nexpected (bun):\n{expected}\nstdout:\n{stdout}\nstderr:\n{stderr}",
            output.status
        );
    }
}

#[test]
fn function_method_cache_rechecks_expandos_and_inheritance() {
    check("function_method_cache", r#"
const first = function (x) { return this.base + x; };
const second = function (x) { return this.base - x; };
const ctx = {base: 6};
function invoke(f) { return f.call(ctx, 2); }
for (let i = 0; i < 150; i++) {
    if (invoke(first) !== 8 || invoke(second) !== 4) throw Error("cold callable");
}
Object.defineProperty(first, "call", {get(){ return () => 3; }, configurable:true});
console.log(invoke(first), invoke(second));
delete first.call;
Object.setPrototypeOf(first, {call(){return 11;}});
console.log(invoke(first), invoke(second));
Object.setPrototypeOf(first, Function.prototype);
console.log(invoke(first));
"#, "3 4\n11 4\n8\n");
}

#[test]
fn materialized_named_sites_recheck_keys_and_descriptors() {
    check("materialized_named_sites", r#"
const tag = Symbol("private");
function row(first, value) {
    const o = {};
    for (let i = 0; i < 12; i++) o["field" + i] = i;
    if (first) o.a = 99;
    o.target = value;
    if (!first) o.a = 99;
    Object.defineProperty(o, tag, {value: 11});
    return o;
}
function read(o) { return o.target; }
function missing(o) { return o.optional; }
function write(o, n) { o.target = n; }
const a = row(true, 1), b = row(false, 2);
for (let i = 0; i < 256; i++) {
    const item = i % 2 ? a : b;
    write(item, i); if (read(item) !== i || missing(item) !== undefined) throw Error("wrong entry");
}
for (const value of [null, undefined, "moved", false, 3.5]) {
    write(b, value);
    if (read(b) !== value || read(a) !== 255) throw Error("wrong live value");
}
delete b.target; b.other = 17; b.target = 19;
console.log(read(a), read(b), b.a, b.other, b[tag]);
Object.defineProperty(a, "target", {get(){return 71}, set(n){this.saved = n}, configurable:true});
write(a, 31); console.log(read(a), a.saved, read(b));
Object.setPrototypeOf(b, {optional: 23}); console.log(missing(a), missing(b));
Object.defineProperty(b, "target", {value: 42, writable: false});
try { write(b, 12); } catch {}
console.log(read(b));
const error = {}, traps = [];
delete b.target;
Object.setPrototypeOf(b, { get target() { traps.push("inherited"); throw error; } });
const proxy = new Proxy(a, { get(o, k) { traps.push(k); throw error; } });
for (const receiver of [b, proxy]) {
    try { read(receiver); throw Error("expected an abrupt completion"); }
    catch (e) { if (e !== error) throw e; }
}
console.log(traps.join(","));
"#, "255 19 99 17 11\n71 31 19\nundefined 23\n42\ninherited,target\n");
}

#[test]
fn hot_reflection_guards() {
    check("hot_reflection", r#"
const p = {x: 3}, a = [4], hop = Object.prototype.hasOwnProperty;
function read(o, k) {
    const d = Object.getOwnPropertyDescriptor(o,k);
    return [hop.call(o,k), Object.hasOwn(o,k), d && d.value, Object.keys(o).join(),
        Reflect.ownKeys(o).length, Object.getOwnPropertySymbols(o).length].join('/');
}
class Row { x = 3; }
const row = new Row(), protoObject = Object.assign(Object.create({parent:1}), {x:3});
for (const object of [row, protoObject]) {
    for (let i=0; i<200; i++) {
        if (read(object, 'x') !== 'true/true/3/x/1/0') throw Error('own fields');
    }
    Object.defineProperty(object, 'x', {get(){ return 4; }, enumerable:false});
    if (read(object, 'x') !== 'true/true///1/0') throw Error('reconfigured fields');
}
for (let i=0; i<200; i++) read(p,'x');
console.log(read(p,'x'));
p.x = 8; p[Symbol('s')] = 7;
Object.defineProperty(p,'x',{enumerable:false});
console.log(read(p,'x'));
for (let i=0; i<200; i++) read(a,'0');
delete a[0]; console.log(read(a,'0'));
const proxy = new Proxy({}, {getOwnPropertyDescriptor() {
    return {value: 9, enumerable: true, configurable: true};
}});
console.log(read(proxy,'x'));
hop.call = () => false; console.log(read(p,'x')); delete hop.call;
function test(o) { return o instanceof Map; }
const child = Object.create(null);
for(let i=0;i<200;i++) test(child);
Object.setPrototypeOf(child, Map.prototype); console.log(test(child));
Object.defineProperty(Map,Symbol.hasInstance,{value:()=>false, configurable:true});
console.log(test(child)); delete Map[Symbol.hasInstance];
function globalRead() { return globalThis['Map']; }
for(let i=0;i<200;i++) globalRead();
const saved = Object.getOwnPropertyDescriptor(globalThis,'Map');
Object.defineProperty(globalThis,'Map',{get(){return 17}, configurable:true});
console.log(globalRead()); Object.defineProperty(globalThis,'Map',saved);
"#, "true/true/3/x/1/0\ntrue/true/8//2/1\nfalse/false///1/0\ntrue/true/9//0/0\nfalse/true/8//2/1\ntrue\nfalse\n17\n");
}

/// A wrapper's forwarding accessors shadow existing fields even after loads/stores have gone hot.
#[test]
fn instance_forwarding_accessors() {
    check("instance_forwarding", r#"
class Box { value = 1; other = 5; }
const box = new Box(), other = new Box(), sym = Symbol();
function read(x) { return x.value; }
function write(x, n) { x.value = n; }
for (let i = 0; i < 100; i++) { write(box, i); read(box); }
Object.defineProperty(box, "value", { get() { return this.other; }, set(n) { this.other = n; }, configurable: true });
let good = true;
for (let i = 0; i < 100; i++) { write(box, i); good &&= read(box) === i; }
Object.defineProperty(box, sym, { get() { return this.value; } });
console.log(good, box.other, box[sym], other.value, Reflect.get(box, "value", other));
console.log(Reflect.deleteProperty(box, sym), Reflect.set(box, sym, 7), delete box.value);
Object.preventExtensions(box);
console.log(Reflect.defineProperty(box, "extra", { value: 3 }), Object.isExtensible(box));
"#, "true 99 99 1 5\nfalse false true\nfalse false\n");
}

/// Native `emit` reads `_events` on each receiver, even after a sibling of the same
/// class replaces its inline field with a getter or the field moves to the prototype.
#[test]
fn native_listener_table_lookup() {
    check("native_listener_table", r#"
const emit = require("events").EventEmitter.prototype.emit;
let seen = "", reads = 0;
const table = id => ({ ping() { seen += id; } });
class A { pad = table("!"); _events = table("a"); }
class B { _events = table("c"); pad = table("!"); }
const a = new A(), sibling = new A();
const fire = receiver => emit.call(receiver, "ping");
fire(a);
a._events = table("b");
fire(a);
fire(new B());
Object.defineProperty(sibling, "_events", { get() { ++reads; return table("g"); } });
fire(a);
fire(sibling);
delete a._events;
A.prototype._events = table("p");
fire(a);
console.log(seen, reads);
"#, "abcbgp 1\n");
}

/// Different insertion orders and a later own method must not reuse another receiver's slot.
#[test]
fn materialized_instance_namespaces() {
    check("materialized_namespaces", r#"
class Counter { value = 0; read() { return this.value; } }
function full(reverse) {
    const obj = new Counter();
    delete obj.value;
    for (let i = 0; i < 80; i++) {
        if (i === (reverse ? 16 : 48)) obj.value = 0;
        obj["p" + (reverse ? 79-i : i)] = i;
    }
    return obj;
}
function step(obj) { obj.value += 1; return obj.read(); }
const a = full(false), b = full(true);
for (let i = 0; i < 200; i++) { step(a); step(b); }
console.log(step(a), step(b), a.p0, b.p0);
b.read = function () { return -this.value; };
console.log(step(a), step(b));
delete b.read;
let saved = 7;
Object.defineProperty(b, "value", {get() { return saved; }, set(v) { saved = 2*v; }});
console.log(step(a), step(b), saved);
"#, "201 201 0 79\n202 -202\n203 16 16\n");
}

#[test]
fn tagged_literals_share_named_loads_but_not_symbols_or_descriptors() {
    check("tagged_literals", r#"
const a = Symbol("tag"), b = Symbol("tag");
const keyed = { [Symbol.toPrimitive]() { return a; } };
const entry = Object.fromEntries([[keyed, 7], [b, 8]]);
if (entry[a] !== 7 || entry[b] !== 8 || ({ [keyed]: 9 })[a] !== 9) throw Error("ToPropertyKey lost the symbol");
const plain = { id: 0, "2": 2 }, tagged = { id: 0, "2": 2 };
Object.defineProperty(tagged, a, { value: 7, configurable: true, writable: true });
tagged[b] = 8;
function step(object) { object.id = object.id + 1; return object.id; }
for (let i = 0; i < 200; i++) { step(plain); step(tagged); }
const keys = Reflect.ownKeys(tagged);
console.log(keys[0], keys[1], keys[2] === a, keys[3] === b, keys.length);
const spread = { ...tagged }, clone = structuredClone(tagged);
console.log(plain.id, tagged.id, spread[b], spread[a], clone.id, clone[b], JSON.stringify(tagged));
delete tagged[a]; tagged[a] = 9;
const symbols = Object.getOwnPropertySymbols(tagged);
console.log(symbols[0] === b, symbols[1] === a, tagged[a]);
Object.defineProperty(tagged, "id", { get() { return this[b] }, set(n) { this[b] = n * 2 } });
console.log(step(tagged), step(plain), Object.getOwnPropertyDescriptor(tagged, "id").get !== undefined);
"#, "2 id true true 4\n200 200 8 undefined 200 undefined {\"2\":2,\"id\":200}\ntrue true 9\n18 201 true\n");
}

/// A symbol slot is not a per-class key. A different instance can recycle the same
/// position for a different symbol; materializing an accessor must stop raw stores.
#[test]
fn symbol_keys_remain_per_instance() {
    check("symbol_slots", r#"
const a = Symbol("key"), b = Symbol("key");
class Holder { [a] = 0; }
const first = new Holder(), second = new Holder();
delete second[a];
second[b] = 10;
function step(obj, key) { const old = obj[key]; obj[key] = old + 1; return old; }
for (let i = 0; i < 100; i++) { step(first, a); step(second, b); }
console.log(first[a], second[b], second[a], first[b]);
let saved = 3;
Object.defineProperty(second, b, { get() { return saved; }, set(n) { saved = 2 * n; } });
console.log(step(second, b), saved, first[a]);
"#, "100 110 undefined undefined\n3 8 100\n");
}

#[test]
fn symbol_pair_beyond_a_machine_word_survives_materialization() {
    let fields: String = (0..64).map(|i| format!("p{i} = {i};")).collect();
    let source = format!(
        "const a=Symbol(), b=Symbol(); class Wide {{ {fields} [a]=7; }}\n\
         const x=new Wide(), y=new Wide(); delete y[a]; y[b]=9;\n\
         for (let i=0;i<100;i++) {{ x[a]++; y[b]++; }}\n\
         Object.defineProperty(x,'p0',{{ get() {{ return 21; }} }});\n\
         console.log(x[a],y[b],x[b],y[a],x.p0,x.p63,Object.getOwnPropertySymbols(x)[0]===a);"
    );
    check("wide_symbol_slot", &source, "107 109 undefined undefined 21 63 true\n");
}

/// A warmed inherited getter runs once per read, including a throwing read; an own
/// descriptor and a reparented prototype each supersede the cached getter.
#[test]
fn inherited_getter_after_warmup() {
    check("inherited_getter", r#"
let reads = 0;
class Counter {
    get count() {
        reads++;
        if (this.fail) throw new Error("closed");
        return this.value;
    }
}
class Channel extends Counter { value = 3; fail = false; }
const channel = new Channel();
function sample(n) {
    let total = 0;
    for (let i = 0; i < n; i++) total += channel.count;
    return total;
}
console.log(sample(200), reads);
channel.fail = true;
try { sample(1); } catch (e) { console.log(e.message, reads); }
Object.defineProperty(channel, "count", { value: 7, configurable: true });
console.log(sample(20), reads);
delete channel.count;
Object.setPrototypeOf(Channel.prototype, { get count() { return this.value + 2; } });
console.log(sample(20), reads);
"#, "600 200\nclosed 201\n140 201\n100 201\n");
}

/// `super.x`, `super[k]` and their calls look `x` up as JavaScript does: from the parent
/// prototype for an instance (a function assigned to it, a getter run on `this`, the native
/// `EventEmitter` methods, `Array.prototype`'s dict past Python's `list`), from the parent
/// constructor for a static (statics assigned outside the class body); every callee that
/// takes `this` gets it, an arrow only its arguments.
#[test]
fn super_members() {
    check("super_members", r#"
const { EventEmitter } = require("events");
class A { get g() { return this === b; } static s() { return this === B; } }
A.prototype.f = function (x, y) { return [this === b, x, y].join(); };
A.prototype.arrow = (x, y) => [x, y].join();
A.sf = function () { return this === B; };
class B extends A {
  f1(x) { return super.f(x, 2); }
  f2(...a) { return super.f(...a); }
  f3(k, x) { return super[k](x, 3); }
  arrow1(x) { return super.arrow(x, 4); }
  vals() { return [super.g, typeof super.s, typeof super.sf, typeof super.nothing, super.constructor === A].join(); }
  static s() { return [super.s(), super.sf(), super["sf"](), typeof super.f].join(); }
}
const b = new B();
let out;
for (let i = 0; i < 50; i++) out = [b.f1(1), b.f2(1, 2), b.f3("f", 1), b.arrow1(1), b.vals(), B.s()];
console.log(out.join(" "));
class E extends EventEmitter {
  on(type, l) { return super.on(type, l); }
  once(...a) { return super.once(...a); }
  fire(k, ...a) { return super[k](...a); }
}
const e = new E();
e.setMaxListeners(100);
let n = 0;
for (let i = 0; i < 50; i++) e.on("x", () => n++) === e || console.log("bad");
e.once("y", (v) => console.log("once", v));
console.log(e.fire("emit", "x"), n, e.fire("emit", "y", 1), e.fire("emit", "y", 2));
class L extends Array {
  p() { return [super.pop(), typeof super.copy, super.slice(0, 1).length, super["join"]("-")].join(); }
  static of2() { return super.of(1, 2).length; }
}
class M extends Map { get(k) { return super.get(k) ?? "none"; } }
for (let i = 0; i < 50; i++) out = [L.from([1, 2, 3]).p(), new L().p(), L.of2(), new M([[1, 2]]).get(1), new M().get(1)];
console.log(out.join(" "));
"#, "true,1,2 true,1,2 true,1,3 1,4 true,undefined,undefined,undefined,true true,true,true,undefined\n\
once 1\ntrue 50 true false\n3,undefined,1,1-2 ,undefined,0, 2 2 none\n");
}

/// A class method taken off its object (`const f = obj.m`, a static passed to a user
/// function, a generator method, a `replace` callback) runs with `this` undefined and its own
/// arguments, beside hot method calls with a receiver (missing arguments, an override
/// reaching `super`, two receiver classes).
#[test]
fn detached_methods() {
    check("detached_methods", r#""use strict";
class Counter {
  constructor() { this.n = 0; }
  add(k, extra) { if (this === undefined) return "detached:" + k + ":" + extra; this.n += k + (extra ?? 0); return this.n; }
  static make(k) { return this === undefined ? "static detached:" + k : new this().add(k); }
  static plain(k) { return "plain:" + k; }
}
class Twice extends Counter {
  add(k) { return typeof this === "object" ? super.add(k * 2) : "twice detached:" + k; }
}
const c = new Counter(), t = new Twice();
const add = c.add, make = Counter.make;
const apply = (fn, ...args) => fn(...args);
const call1 = (fn, x) => fn(x);
let receiver = 0, detached = "";
for (let i = 0; i < 300; i++) {
  receiver += c.add(i) + c.add(i, 1) + t.add(i);
  const shapes = [c, t];
  receiver += shapes[i & 1].add(1);
  if (i % 100 === 0) detached += add(i, i + 1) + " " + call1(add, i) + " " + apply(make, i) + " " + call1(Counter.plain, i) + ";";
  if (i === 299) detached += call1(t.add, i) + ";";
}
console.log(receiver, c.n, t.n);
console.log(detached);
console.log(add.call(c, 1, 2), Reflect.apply(add, undefined, [3, 4]), [1, 2].map(add).join(), make(5), Counter.make(5));
console.log(add.length, make.length, typeof add.bind(c)(1));
class Gen { constructor() { this.k = 10; } *items(n) { for (let i = 0; i < n; i++) yield this === undefined ? "u" + i : this.k + i; } }
const gen = new Gen(), items = gen.items;
console.log([...gen.items(2)].join(), [...items(2)].join(), "ab".replace("a", add));
// The native .apply entry must pass the full argument slice to the slow binder,
// even when the rest/arguments input is much longer than the callee's frame.
function many(first, ...rest) { return [this.n, first, rest.length, rest[99], arguments[100]].join(); }
console.log(many.apply({n: -1}, Array.from({length: 101}, (_, i) => i)));
"#, "36190925 90150 90000\n\
detached:0:1 detached:0:undefined static detached:0 plain:0;detached:100:101 detached:100:undefined static detached:100 plain:100;\
detached:200:201 detached:200:undefined static detached:200 plain:200;twice detached:299;\n\
90153 detached:3:4 detached:1:0,detached:2:1 static detached:5 5\n2 1 number\n10,11 u0,u1 detached:a:0b\n-1,0,100,100,100\n");
}

/// A class getter or setter taken from its property descriptor (instance and static) runs
/// with `this` undefined and its own argument when called plainly, its receiver through
/// `.call`, beside hot property loads and stores, a private getter and a `super` getter.
#[test]
fn detached_accessors() {
    check("detached_accessors", r#""use strict";
const tag = (t) => t === undefined ? "u" : typeof t;
class Box {
  constructor() { this.v = 1; }
  get value() { return this === undefined ? "get:u" : this.v; }
  set value(x) { if (this === undefined) { console.log("set:u", x); return; } this.v = x; }
  static get kind() { return tag(this); }
  static set kind(x) { console.log("static set", tag(this), x); }
  get #secret() { return tag(this) + this.v; }
  peek() { return this.#secret; }
}
class Sub extends Box { get value() { return "sub:" + super.value; } }
const b = new Box(), s = new Sub();
const desc = Object.getOwnPropertyDescriptor(Box.prototype, "value");
const get = desc.get, set = desc.set;
const sdesc = Object.getOwnPropertyDescriptor(Box, "kind");
let total = 0;
for (let i = 0; i < 300; i++) { b.value = i; total += b.value; total += s.value.length; }
console.log(total, b.value, s.value, b.peek());
console.log(get(), get.call(b), Reflect.apply(get, undefined, []), [b].map((o) => get.call(o)).join());
set(5); set.call(b, 7); console.log(b.value);
const call0 = (f) => f(), call1 = (f, x) => f(x);
console.log(call0(get), call0(sdesc.get), sdesc.get.call(Box), Box.kind);
call1(set, 9); call1(sdesc.set, 1); Box.kind = 2;
console.log(typeof get, get.length, set.length, get.name, set.name);
"#, "46350 299 sub:1 object299\nget:u 299 get:u 299\nset:u 5\n7\nget:u u function function\nset:u 9\n\
static set u 1\nstatic set function 2\nfunction 0 1 get value set value\n");
}

/// A user class: methods, accessors, statics (with a static and an instance member sharing a key), symbol members, Symbol.toStringTag, `Object.defineProperty` redefinitions, deletion, `for-in`, freezing.
#[test]
fn classes() {
    check("classes", SCRIPT_CLASSES, EXPECTED_CLASSES);
}

const SCRIPT_CLASSES: &str = r####"const sym = Symbol("s");
class A {
  constructor() { this.x = 1; }
  m() { return 1; }
  get g() { return 2; }
  set g(v) {}
  get onlyGet() { return 3; }
  [sym]() { return 4; }
  get [Symbol.toStringTag]() { return "AA"; }
  static s() {}
  static sf = 5;
  static get sg() { return 6; }
}
class B extends A { n() {} static t() {} }
const show = (o) => {
  console.log(JSON.stringify(Reflect.ownKeys(o).map(String)));
  for (const k of Reflect.ownKeys(o)) {
    const d = Object.getOwnPropertyDescriptor(o, k);
    console.log(String(k), Object.keys(d).join(","), d.writable, d.enumerable, d.configurable, typeof d.value, typeof d.get, typeof d.set);
  }
};
show(A.prototype); show(A); show(B.prototype); show(B);
console.log(JSON.stringify([Object.keys(A.prototype), Object.getOwnPropertyNames(A), Object.getOwnPropertySymbols(A.prototype).map(String)]));
const a = new A();
console.log(String(a), Object.prototype.toString.call(a));
Object.defineProperty(A.prototype, "m", { enumerable: true });
console.log(JSON.stringify(Object.keys(A.prototype)));
for (const k in a) console.log("forin", k);
Object.defineProperty(A.prototype, "m", { writable: false });
try { a.m = 5; } catch (e) { console.log(e.constructor.name); } console.log(a.m === A.prototype.m, Object.hasOwn(a, "m"));
Object.defineProperty(A.prototype, "m", { get() { return "getter"; } });
console.log(a.m, JSON.stringify(Object.getOwnPropertyDescriptor(A.prototype, "m")));
Object.defineProperty(A.prototype, sym, { value: 9, enumerable: false });
console.log(a[sym]);
Object.defineProperty(A.prototype, Symbol.toStringTag, { value: "Zed" });
console.log(String(a));
delete A.prototype.m; console.log(a.m, "m" in a);
Object.defineProperty(A, "s2", { value: 1, enumerable: true });
console.log(JSON.stringify([Object.keys(A), Object.getOwnPropertyNames(A)]));
Object.freeze(A.prototype);
console.log(Object.isFrozen(A.prototype), Object.isExtensible(A.prototype));
try { "use strict"; A.prototype.zz = 1; } catch (e) { console.log(e.constructor.name); }
console.log(A.prototype.zz);
Object.freeze(A);
console.log(Object.isFrozen(A));
try { A.q = 1; } catch (e) { console.log(e.constructor.name); }
console.log(A.q);

{
class A3 { m(){} static s(){ return this === A; } static get sg(){ return this === A ? "sg-ok" : "bad"; } static set sg(v){ A3.sv = v; } static sf = 5; }
class B3 extends A3 {}
console.log(A3.name, A3.length, typeof A3.call, A3.s(), A3.sg, B3.sg, B3.s());
A3.sg = 3; console.log(A3.sv);
console.log(JSON.stringify([Object.getOwnPropertyNames(A), Object.getOwnPropertyNames(A3.prototype)]));
console.log(JSON.stringify(Object.getOwnPropertyDescriptor(A3, "sf"), (k, v) => typeof v === "function" ? "fn:" + v.name : v));
console.log(JSON.stringify(Object.getOwnPropertyDescriptor(A3, "s"), (k, v) => typeof v === "function" ? "fn:" + v.name : v));
console.log(JSON.stringify(Object.getOwnPropertyDescriptor(A3, "name"), (k, v) => typeof v === "function" ? "fn:" + v.name : v));
const sym = Symbol("k");
class C { [sym]() { return 1; } static [sym]() { return 2; } get [Symbol.toStringTag]() { return "CC"; } }
console.log(new C()[sym](), C[sym](), Object.prototype.toString.call(new C()));
for (const k in new C()) console.log("k", k);
class D { a = 1; m() {} }
const d = new D(); d.m2 = 1;
for (const k in d) console.log("dk", k);
console.log(Object.keys(D.prototype));

}
"####;

const EXPECTED_CLASSES: &str = r####"["constructor","m","g","onlyGet","Symbol(s)","Symbol(Symbol.toStringTag)"]
constructor value,writable,enumerable,configurable true false true function undefined undefined
m value,writable,enumerable,configurable true false true function undefined undefined
g get,set,enumerable,configurable undefined false true undefined function function
onlyGet get,set,enumerable,configurable undefined false true undefined function undefined
Symbol(s) value,writable,enumerable,configurable true false true function undefined undefined
Symbol(Symbol.toStringTag) get,set,enumerable,configurable undefined false true undefined function undefined
["length","name","prototype","s","sg","sf"]
length value,writable,enumerable,configurable false false true number undefined undefined
name value,writable,enumerable,configurable false false true string undefined undefined
prototype value,writable,enumerable,configurable false false false object undefined undefined
s value,writable,enumerable,configurable true false true function undefined undefined
sg get,set,enumerable,configurable undefined false true undefined function undefined
sf value,writable,enumerable,configurable true true true number undefined undefined
["constructor","n"]
constructor value,writable,enumerable,configurable true false true function undefined undefined
n value,writable,enumerable,configurable true false true function undefined undefined
["length","name","prototype","t"]
length value,writable,enumerable,configurable false false true number undefined undefined
name value,writable,enumerable,configurable false false true string undefined undefined
prototype value,writable,enumerable,configurable false false false object undefined undefined
t value,writable,enumerable,configurable true false true function undefined undefined
[[],["length","name","prototype","s","sg","sf"],["Symbol(s)","Symbol(Symbol.toStringTag)"]]
[object AA] [object AA]
["m"]
forin x
forin m
TypeError
true false
getter {"enumerable":true,"configurable":true}
9
[object Zed]
undefined false
[["sf","s2"],["length","name","prototype","s","sg","sf","s2"]]
true false
TypeError
undefined
true
TypeError
undefined
A3 0 function false bad bad false
3
[["length","name","prototype","s","sg","sf","s2"],["constructor","m"]]
{"value":5,"writable":true,"enumerable":true,"configurable":true}
{"value":"fn:s","writable":true,"enumerable":false,"configurable":true}
{"value":"A3","writable":false,"enumerable":false,"configurable":true}
1 2 [object CC]
dk a
dk m2
[]
"####;

/// Hot loops that read a prototype method, an accessor, a static and a function's `call` while the property is redefined as a getter, made non-writable or deleted mid-loop.
#[test]
fn redefine() {
    check("redefine", SCRIPT_REDEFINE, EXPECTED_REDEFINE);
}

const SCRIPT_REDEFINE: &str = r####"// hot loops: method read then redefinition mid-loop
class A { m() { return 1; } get g() { return 2; } }
const a = new A();
let out = [];
for (let i = 0; i < 40; i++) {
  if (i === 10) Object.defineProperty(A.prototype, "m", { get() { return () => 7; } });
  if (i === 20) Object.defineProperty(A.prototype, "m", { value: () => 9, writable: false });
  if (i === 30) delete A.prototype.m;
  let r;
  try { r = a.m(); } catch (e) { r = "threw"; }
  out.push(r);
}
console.log(out.join(","));
out = [];
for (let i = 0; i < 40; i++) {
  if (i === 15) Object.defineProperty(A.prototype, "g", { value: 5, writable: true });
  if (i === 25) Object.defineProperty(A.prototype, "g", { value: 6, writable: false });
  try { a.g = 100 + i; } catch (e) { out.push("T"); }
  out.push(a.g);
  if (i === 30) delete a.g;
}
console.log(out.join(","));
class B { static s() { return "s"; } }
out = [];
for (let i = 0; i < 30; i++) {
  if (i === 10) B.s = () => "t";
  if (i === 20) Object.defineProperty(B, "s", { get() { return () => "u"; } });
  out.push(B.s());
}
console.log(out.join(","));
function f() {}
out = [];
for (let i = 0; i < 30; i++) {
  if (i === 10) f.call = () => "own";
  if (i === 20) delete f.call;
  out.push(String(f.call(null)));
}
console.log(out.join(","));
"####;

const EXPECTED_REDEFINE: &str = r####"1,1,1,1,1,1,1,1,1,1,7,7,7,7,7,7,7,7,7,7,9,9,9,9,9,9,9,9,9,9,threw,threw,threw,threw,threw,threw,threw,threw,threw,threw
T,2,T,2,T,2,T,2,T,2,T,2,T,2,T,2,T,2,T,2,T,2,T,2,T,2,T,2,T,2,115,116,117,118,119,120,121,122,123,124,125,126,127,128,129,130,T,6,T,6,T,6,T,6,T,6,T,6,T,6,T,6,T,6
s,s,s,s,s,s,s,s,s,s,t,t,t,t,t,t,t,t,t,t,u,u,u,u,u,u,u,u,u,u
undefined,undefined,undefined,undefined,undefined,undefined,undefined,undefined,undefined,undefined,own,own,own,own,own,own,own,own,own,own,undefined,undefined,undefined,undefined,undefined,undefined,undefined,undefined,undefined,undefined
"####;

/// Own `length`/`name`/`prototype` of compiled functions, `defineProperty` with accessors, delete, `setPrototypeOf`, class `name`, inherited `Symbol.toStringTag`, error constructors, writable `Error.stackTraceLimit`.
#[test]
fn functions() {
    check("functions", SCRIPT_FUNCTIONS, EXPECTED_FUNCTIONS);
}

const SCRIPT_FUNCTIONS: &str = r####"function f(a, b) {}
console.log(JSON.stringify(Object.getOwnPropertyNames(f)), JSON.stringify(Reflect.ownKeys(f).map(String)));
for (const k of ["length","name","prototype"]) console.log(k, JSON.stringify(Object.getOwnPropertyDescriptor(f, k)));
const arrow = (x) => x; console.log(JSON.stringify(Object.getOwnPropertyNames(arrow)));
const o = { m() {} }; console.log(JSON.stringify(Object.getOwnPropertyNames(o.m)));
async function af() {} console.log(JSON.stringify(Object.getOwnPropertyNames(af)));
function* g() {} console.log(JSON.stringify(Object.getOwnPropertyNames(g)), JSON.stringify(Object.getOwnPropertyDescriptor(g, "prototype")));
Object.defineProperty(f, "x", { value: 1, enumerable: false });
f.y = 2;
Object.defineProperty(f, "z", { get() { return 3; }, configurable: true });
console.log(f.x, f.y, f.z, JSON.stringify(Object.keys(f)), JSON.stringify(Object.getOwnPropertyNames(f)));
delete f.y; delete f.z; console.log(f.y, f.z, JSON.stringify(Object.getOwnPropertyNames(f)));
const P = { hello() { return "hi"; } };
Object.setPrototypeOf(f, P); console.log(f.hello(), Object.getPrototypeOf(f) === P);
class A { static x = 1; } console.log(JSON.stringify(Reflect.ownKeys(A)), A.name);
const Q = {}; Object.defineProperty(Q, Symbol.toStringTag, { get() { return "Qt"; } });
console.log(Object.prototype.toString.call(Object.create(Q)));
console.log((new TypeError()).constructor.name, new RangeError("x").constructor === RangeError);
Error.stackTraceLimit = 3; console.log(Error.stackTraceLimit);
try { f.name = "zz"; } catch (e) { console.log(e.constructor.name); }
"####;

const EXPECTED_FUNCTIONS: &str = r####"["length","name","prototype"] ["length","name","prototype"]
length {"value":2,"writable":false,"enumerable":false,"configurable":true}
name {"value":"f","writable":false,"enumerable":false,"configurable":true}
prototype {"value":{},"writable":true,"enumerable":false,"configurable":false}
["length","name"]
["length","name"]
["length","name"]
["length","name","prototype"] {"value":{},"writable":true,"enumerable":false,"configurable":false}
1 2 3 ["y"] ["length","name","prototype","x","y","z"]
undefined undefined ["length","name","prototype","x"]
hi true
["length","name","prototype","x"] A
[object Qt]
TypeError true
3
TypeError
"####;

/// `Object.setPrototypeOf` on typed arrays, arrays, functions and class instances; own keys of errors; a method read from an instance.
#[test]
fn reshape() {
    check("reshape", SCRIPT_RESHAPE, EXPECTED_RESHAPE);
}

const SCRIPT_RESHAPE: &str = r####"// [[SetPrototypeOf]] on non-dict objects
class Base { hello() { return "hello " + this.length; } }
const u8 = new Uint8Array(3);
const P = { tag() { return "P:" + this.length; } };
Object.setPrototypeOf(u8, P);
console.log(u8.tag(), Object.getPrototypeOf(u8) === P, u8.length, u8[0]);
const arr = [1, 2];
Object.setPrototypeOf(arr, P);
console.log(arr.tag(), Object.getPrototypeOf(arr) === P, Array.isArray(arr), typeof arr.push);
function f() {}
Object.setPrototypeOf(f, P);
console.log(f.tag(), Object.getPrototypeOf(f) === P);
class A { a() { return "a"; } }
class B { b() { return "b"; } }
const x = new A();
Object.setPrototypeOf(x, B.prototype);
console.log(x.b(), x instanceof B, x instanceof A, Object.getPrototypeOf(x) === B.prototype);
class Buf extends Uint8Array { hi() { return "buf" + this.length; } }
const raw = new Uint8Array(2);
Object.setPrototypeOf(raw, Buf.prototype);
console.log(raw.hi(), raw instanceof Buf, raw instanceof Uint8Array, raw.length);
const e = new TypeError("boom", { cause: 1 });
console.log(JSON.stringify(Object.keys(e)), Object.getOwnPropertyNames(e).includes("__js_stack__"), e.constructor.name, e.name, String(e));
const ks = []; for (const k in e) ks.push(k); console.log(JSON.stringify(ks));
class MyErr extends Error { constructor(m) { super(m); this.extra = 1; } }
const m = new MyErr("x"); console.log(JSON.stringify(Object.keys(m)), m.name, m.constructor.name, String(m), m instanceof Error);
class C2 { close() {} }
const g = new C2().close; console.log(typeof g, g.name, g.bind(null).name);
"####;

const EXPECTED_RESHAPE: &str = r####"P:undefined true undefined 0
P:2 true true undefined
P:0 true
b true false true
buf2 true true 2
[] false TypeError TypeError TypeError: boom
[]
["extra"] Error MyErr Error: x true
function close bound close
"####;

/// The builtin constructors and prototypes: `name`, `length`, own keys in order and their attributes.
#[test]
fn builtins() {
    check("builtins", SCRIPT_BUILTINS, EXPECTED_BUILTINS);
}

const SCRIPT_BUILTINS: &str = r####"// Members x2 does not implement yet (other workstreams add them), and x2's own extensions
// that Bun lacks: left out of the listings on both sides, so this test fixes the order and
// attributes of everything else.
const missing = new Set([
  "RegExp.prototype.stream", "ArrayBuffer.fromBuffer", "ArrayBuffer.prototype.immutable",
  "ArrayBuffer.prototype.sliceToImmutable", "ArrayBuffer.prototype.transferToImmutable",
  "Object.prototype.__defineGetter__", "Object.prototype.__defineSetter__",
  "Object.prototype.__lookupGetter__", "Object.prototype.__lookupSetter__", "Object.prototype.__proto__",
  "Function.prototype.arguments", "Function.prototype.caller", "Function.prototype.@hasInstance",
  "Map.groupBy", "Map.prototype.getOrInsert", "Map.prototype.getOrInsertComputed", "Set.prototype.union",
  "Set.prototype.intersection", "Set.prototype.difference", "Set.prototype.symmetricDifference",
  "Set.prototype.isSubsetOf", "Set.prototype.isSupersetOf", "Set.prototype.isDisjointFrom",
  "WeakMap.prototype.getOrInsert", "WeakMap.prototype.getOrInsertComputed",
  "Date.prototype.toTemporalInstant", "RegExp.input", "RegExp.$_", "RegExp.multiline", "RegExp.$*",
  "RegExp.lastMatch", "RegExp.$&", "RegExp.lastParen", "RegExp.$+", "RegExp.leftContext", "RegExp.$`",
  "RegExp.rightContext", "RegExp.$'", "RegExp.$1", "RegExp.$2", "RegExp.$3", "RegExp.$4", "RegExp.$5",
  "RegExp.$6", "RegExp.$7", "RegExp.$8", "RegExp.$9", "RegExp.escape", "RegExp.prototype.compile",
  "RegExp.prototype.@match", "RegExp.prototype.@matchAll", "RegExp.prototype.@replace",
  "RegExp.prototype.@search", "RegExp.prototype.@split", "DataView.BYTES_PER_ELEMENT",
  "Uint8Array.prototype.setFromBase64", "Uint8Array.prototype.setFromHex", "Uint8Array.prototype.toBase64",
  "Uint8Array.prototype.toHex",
]);
const names = ["Object","Function","Array","Map","Set","WeakMap","WeakSet","Promise","Date","RegExp","Error","TypeError","RangeError","SyntaxError","ReferenceError","EvalError","URIError","AggregateError","ArrayBuffer","SharedArrayBuffer","DataView","Int8Array","Uint8Array","Float64Array","BigInt64Array","String","Number","Boolean","Symbol","BigInt","Proxy"];
const flags = (d) => d ? (d.get || d.set ? "A" : "D") + (d.writable ? "W" : "") + (d.enumerable ? "E" : "") + (d.configurable ? "C" : "") : "-";
const shown = (k) => typeof k === "symbol" ? "@" + k.description.slice(7) : k;
const keys = (o, owner) => Reflect.ownKeys(o).filter(k => !missing.has(owner + "." + shown(k))).map(k => shown(k) + ":" + flags(Object.getOwnPropertyDescriptor(o, k))).join(" ");
for (const n of names) {
  const C = globalThis[n];
  if (!C) { console.log(n, "MISSING"); continue; }
  console.log(n, typeof C, C.name, C.length, Object.getPrototypeOf(C) === Function.prototype ? "Function.prototype" : Object.getPrototypeOf(C).name);
  console.log("  statics", keys(C, n));
  if (C.prototype) {
    console.log("  proto", keys(C.prototype, n + ".prototype"));
    console.log("  proto.constructor", C.prototype.constructor === C, Object.keys(C.prototype).length);
  }
}
console.log(Object.getPrototypeOf(new Map()) === Map.prototype, new Map() instanceof Map, Object.prototype.toString.call(new Map()), String(new Map()));
console.log(Object.getPrototypeOf(new Date(0)) === Date.prototype, typeof Date.prototype.getTime, Date.prototype.constructor === Date);
console.log(Object.getPrototypeOf(new TypeError("x")) === TypeError.prototype, Object.getPrototypeOf(TypeError.prototype) === Error.prototype, Object.getPrototypeOf(TypeError) === Error);
console.log(Object.getPrototypeOf(Uint8Array.prototype) === Object.getPrototypeOf(Int8Array.prototype), Object.getPrototypeOf(Uint8Array) === Object.getPrototypeOf(Int8Array));
console.log([].constructor === Array, "".constructor === String, ({}).constructor === Object, (1).constructor === Number);
Error.stackTraceLimit = 3; console.log(Error.stackTraceLimit);
Map.prototype.extra = function () { return this.size; };
console.log(new Map([[1, 2]]).extra(), JSON.stringify(Object.keys(Map.prototype)));
delete Map.prototype.extra;
let n = 0; for (const k in []) n++; for (const k in new Map()) n++; console.log(n);
"####;

const EXPECTED_BUILTINS: &str = r####"Object function Object 1 Function.prototype
  statics getPrototypeOf:DWC setPrototypeOf:DWC getOwnPropertyDescriptor:DWC getOwnPropertyDescriptors:DWC getOwnPropertyNames:DWC getOwnPropertySymbols:DWC keys:DWC defineProperty:DWC defineProperties:DWC create:DWC seal:DWC freeze:DWC preventExtensions:DWC isSealed:DWC isFrozen:DWC isExtensible:DWC is:DWC assign:DWC values:DWC entries:DWC fromEntries:DWC length:DC name:DC prototype:D hasOwn:DWC groupBy:DWC
  proto toString:DWC toLocaleString:DWC valueOf:DWC hasOwnProperty:DWC propertyIsEnumerable:DWC isPrototypeOf:DWC constructor:DWC
  proto.constructor true 0
Function function Function 1 Function.prototype
  statics length:DC name:DC prototype:D
  proto length:DC name:DC toString:DWC apply:DWC call:DWC bind:DWC constructor:DWC
  proto.constructor true 0
Array function Array 1 Function.prototype
  statics from:DWC length:DC name:DC prototype:D of:DWC isArray:DWC fromAsync:DWC @species:AC
  proto length:DW toString:DWC values:DWC toLocaleString:DWC concat:DWC fill:DWC join:DWC pop:DWC push:DWC reverse:DWC shift:DWC slice:DWC sort:DWC splice:DWC unshift:DWC every:DWC forEach:DWC some:DWC indexOf:DWC lastIndexOf:DWC filter:DWC flat:DWC flatMap:DWC reduce:DWC reduceRight:DWC map:DWC keys:DWC entries:DWC find:DWC findLast:DWC findIndex:DWC findLastIndex:DWC includes:DWC copyWithin:DWC at:DWC toReversed:DWC toSorted:DWC toSpliced:DWC with:DWC constructor:DWC @iterator:DWC @unscopables:DC
  proto.constructor true 0
Map function Map 0 Function.prototype
  statics length:DC name:DC prototype:D @species:AC
  proto clear:DWC delete:DWC entries:DWC forEach:DWC get:DWC has:DWC keys:DWC set:DWC size:AC values:DWC constructor:DWC @iterator:DWC @toStringTag:DC
  proto.constructor true 0
Set function Set 0 Function.prototype
  statics length:DC name:DC prototype:D @species:AC
  proto add:DWC clear:DWC delete:DWC entries:DWC forEach:DWC has:DWC keys:DWC size:AC values:DWC constructor:DWC @iterator:DWC @toStringTag:DC
  proto.constructor true 0
WeakMap function WeakMap 0 Function.prototype
  statics length:DC name:DC prototype:D
  proto delete:DWC get:DWC has:DWC set:DWC constructor:DWC @toStringTag:DC
  proto.constructor true 0
WeakSet function WeakSet 0 Function.prototype
  statics length:DC name:DC prototype:D
  proto delete:DWC has:DWC add:DWC constructor:DWC @toStringTag:DC
  proto.constructor true 0
Promise function Promise 1 Function.prototype
  statics length:DC name:DC resolve:DWC reject:DWC race:DWC all:DWC allSettled:DWC any:DWC withResolvers:DWC prototype:D try:DWC @species:AC
  proto finally:DWC then:DWC catch:DWC constructor:DWC @toStringTag:DC
  proto.constructor true 0
Date function Date 7 Function.prototype
  statics parse:DWC UTC:DWC now:DWC length:DC name:DC prototype:D
  proto toString:DWC toISOString:DWC toDateString:DWC toTimeString:DWC toLocaleString:DWC toLocaleDateString:DWC toLocaleTimeString:DWC valueOf:DWC getTime:DWC getFullYear:DWC getUTCFullYear:DWC getMonth:DWC getUTCMonth:DWC getDate:DWC getUTCDate:DWC getDay:DWC getUTCDay:DWC getHours:DWC getUTCHours:DWC getMinutes:DWC getUTCMinutes:DWC getSeconds:DWC getUTCSeconds:DWC getMilliseconds:DWC getUTCMilliseconds:DWC getTimezoneOffset:DWC getYear:DWC setTime:DWC setMilliseconds:DWC setUTCMilliseconds:DWC setSeconds:DWC setUTCSeconds:DWC setMinutes:DWC setUTCMinutes:DWC setHours:DWC setUTCHours:DWC setDate:DWC setUTCDate:DWC setMonth:DWC setUTCMonth:DWC setFullYear:DWC setUTCFullYear:DWC setYear:DWC toJSON:DWC toUTCString:DWC toGMTString:DWC constructor:DWC @toPrimitive:DC
  proto.constructor true 0
RegExp function RegExp 2 Function.prototype
  statics length:DC name:DC prototype:D @species:AC
  proto exec:DWC toString:DWC global:AC dotAll:AC hasIndices:AC ignoreCase:AC multiline:AC sticky:AC unicode:AC unicodeSets:AC source:AC flags:AC test:DWC constructor:DWC
  proto.constructor true 0
Error function Error 1 Function.prototype
  statics length:DC name:DC prototype:D stackTraceLimit:DWEC captureStackTrace:DWC isError:DWC appendStackTrace:DWC prepareStackTrace:DWC
  proto toString:DWC name:DWC message:DWC constructor:DWC
  proto.constructor true 0
TypeError function TypeError 1 Error
  statics length:DC name:DC prototype:D
  proto name:DWC message:DWC constructor:DWC
  proto.constructor true 0
RangeError function RangeError 1 Error
  statics length:DC name:DC prototype:D
  proto name:DWC message:DWC constructor:DWC
  proto.constructor true 0
SyntaxError function SyntaxError 1 Error
  statics length:DC name:DC prototype:D
  proto name:DWC message:DWC constructor:DWC
  proto.constructor true 0
ReferenceError function ReferenceError 1 Error
  statics length:DC name:DC prototype:D
  proto name:DWC message:DWC constructor:DWC
  proto.constructor true 0
EvalError function EvalError 1 Error
  statics length:DC name:DC prototype:D
  proto name:DWC message:DWC constructor:DWC
  proto.constructor true 0
URIError function URIError 1 Error
  statics length:DC name:DC prototype:D
  proto name:DWC message:DWC constructor:DWC
  proto.constructor true 0
AggregateError function AggregateError 2 Error
  statics length:DC name:DC prototype:D
  proto name:DWC message:DWC constructor:DWC
  proto.constructor true 0
ArrayBuffer function ArrayBuffer 1 Function.prototype
  statics length:DC name:DC prototype:D isView:DWC @species:AC
  proto slice:DWC byteLength:AC resize:DWC transfer:DWC transferToFixedLength:DWC resizable:AC maxByteLength:AC detached:AC constructor:DWC @toStringTag:DC
  proto.constructor true 0
SharedArrayBuffer function SharedArrayBuffer 1 Function.prototype
  statics length:DC name:DC prototype:D @species:AC
  proto slice:DWC byteLength:AC grow:DWC growable:AC maxByteLength:AC constructor:DWC @toStringTag:DC
  proto.constructor true 0
DataView function DataView 1 Function.prototype
  statics length:DC name:DC prototype:D
  proto getInt8:DWC getUint8:DWC getInt16:DWC getUint16:DWC getInt32:DWC getUint32:DWC getFloat16:DWC getFloat32:DWC getFloat64:DWC getBigInt64:DWC getBigUint64:DWC setInt8:DWC setUint8:DWC setInt16:DWC setUint16:DWC setInt32:DWC setUint32:DWC setFloat16:DWC setFloat32:DWC setFloat64:DWC setBigInt64:DWC setBigUint64:DWC buffer:AC byteOffset:AC byteLength:AC constructor:DWC @toStringTag:DC
  proto.constructor true 0
Int8Array function Int8Array 3 TypedArray
  statics length:DC name:DC prototype:D BYTES_PER_ELEMENT:D
  proto BYTES_PER_ELEMENT:D constructor:DWC
  proto.constructor true 0
Uint8Array function Uint8Array 3 TypedArray
  statics length:DC name:DC prototype:D BYTES_PER_ELEMENT:D fromBase64:DWC fromHex:DWC
  proto BYTES_PER_ELEMENT:D constructor:DWC
  proto.constructor true 0
Float64Array function Float64Array 3 TypedArray
  statics length:DC name:DC prototype:D BYTES_PER_ELEMENT:D
  proto BYTES_PER_ELEMENT:D constructor:DWC
  proto.constructor true 0
BigInt64Array function BigInt64Array 3 TypedArray
  statics length:DC name:DC prototype:D BYTES_PER_ELEMENT:D
  proto BYTES_PER_ELEMENT:D constructor:DWC
  proto.constructor true 0
String function String 1 Function.prototype
  statics length:DC name:DC fromCharCode:DWC fromCodePoint:DWC raw:DWC prototype:D
  proto length:D anchor:DWC big:DWC bold:DWC blink:DWC fixed:DWC fontcolor:DWC fontsize:DWC italics:DWC link:DWC small:DWC strike:DWC sub:DWC sup:DWC toString:DWC valueOf:DWC charAt:DWC charCodeAt:DWC codePointAt:DWC concat:DWC indexOf:DWC lastIndexOf:DWC replace:DWC replaceAll:DWC repeat:DWC padStart:DWC padEnd:DWC slice:DWC substr:DWC at:DWC substring:DWC toLowerCase:DWC toUpperCase:DWC localeCompare:DWC toLocaleLowerCase:DWC toLocaleUpperCase:DWC trim:DWC startsWith:DWC endsWith:DWC includes:DWC match:DWC search:DWC matchAll:DWC split:DWC normalize:DWC trimStart:DWC trimLeft:DWC trimEnd:DWC trimRight:DWC isWellFormed:DWC toWellFormed:DWC constructor:DWC @iterator:DWC
  proto.constructor true 0
Number function Number 1 Function.prototype
  statics length:DC name:DC isFinite:DWC isNaN:DWC isSafeInteger:DWC prototype:D EPSILON:D MAX_VALUE:D MIN_VALUE:D MAX_SAFE_INTEGER:D MIN_SAFE_INTEGER:D NEGATIVE_INFINITY:D POSITIVE_INFINITY:D NaN:D parseInt:DWC parseFloat:DWC isInteger:DWC
  proto toLocaleString:DWC valueOf:DWC toFixed:DWC toExponential:DWC toPrecision:DWC toString:DWC constructor:DWC
  proto.constructor true 0
Boolean function Boolean 1 Function.prototype
  statics length:DC name:DC prototype:D
  proto toString:DWC valueOf:DWC constructor:DWC
  proto.constructor true 0
Symbol function Symbol 0 Function.prototype
  statics for:DWC keyFor:DWC length:DC name:DC prototype:D hasInstance:D isConcatSpreadable:D asyncIterator:D iterator:D match:D matchAll:D replace:D search:D species:D split:D toPrimitive:D toStringTag:D unscopables:D dispose:D asyncDispose:D
  proto description:AC toString:DWC valueOf:DWC constructor:DWC @toPrimitive:DC @toStringTag:DC
  proto.constructor true 0
BigInt function BigInt 1 Function.prototype
  statics asUintN:DWC asIntN:DWC length:DC name:DC prototype:D
  proto toString:DWC toLocaleString:DWC valueOf:DWC constructor:DWC @toStringTag:DC
  proto.constructor true 0
Proxy function Proxy 2 Function.prototype
  statics length:DC name:DC revocable:DWC
true true [object Map] [object Map]
true function true
true true true
true true
true true true true
3
1 ["extra"]
0
"####;

#[test]
fn computed_keys_and_in_follow_live_layouts() {
    check("computed_keys_and_in", r#"
const ks = ["alpha", "beta", "gamma"], gone = ["delta", "eps", "zeta"];
function get(o, k) { return o[k]; }
function set(o, k, v) { o[k] = v; }
function has(k, o) { return k in o; }
function at(s, i) { return s[i]; }
const o = {alpha: 1, beta: 2, gamma: 3};
let n = 0;
for (let i = 0; i < 300; i++) {
    set(o, ks[i % 3], i);
    n += get(o, ks[i % 3]) + has(ks[i % 3], o) + has(gone[i % 3], o) + (at("abcdefgh", i & 7) === "c");
}
console.log(n, o.alpha, o.beta, o.gamma);
const built = ["al", "pha"].join("");
console.log(get(o, built), has(built, o), get(o, "toString") === Object.prototype.toString, has("toString", o));
Object.defineProperty(Object.prototype, "delta", {get() { return "inherited"; }, configurable: true});
console.log(get(o, "delta"), has("delta", o), has("eps", o));
delete Object.prototype.delta;
console.log(get(o, "delta"), has("delta", o));
o.extra = 5; delete o.beta;
console.log(has("extra", o), has("beta", o), get(o, "beta"), get(o, "extra"));
set(o, "beta", {v: 1}); set(o, "gamma", -0);
console.log(get(o, "beta").v, Object.is(get(o, "gamma"), -0));
const frozen = Object.freeze({alpha: 1});
try { set(frozen, "alpha", 2); } catch (e) { console.log(e.constructor.name); }
console.log(get(frozen, "alpha"));
const proxy = new Proxy({alpha: 1}, {has(t, k) { return k === "beta"; }});
console.log(has("alpha", proxy), has("beta", proxy), has("x", Object.create(null)), has("x", globalThis));
for (const bad of [null, "str", 3]) {
    try { has("x", bad); } catch (e) { console.log(e.constructor.name); }
}
console.log(has(0, [1]), has(1, [1, , 3]), has("length", [1]), has(Symbol.iterator, []));
console.log(at("abc", 3), at("abc", -1), at("abc", -0), at("abc", "1"), at("a\u20acb", 1), at("\xe9t\xe9", 0));
"#, "45188 297 298 299\n297 true true true\ninherited true false\nundefined false\ntrue false undefined 5\n1 true\nTypeError\n1\nfalse true false false\nTypeError\nTypeError\nTypeError\ntrue false true true\nundefined undefined a b € é\n");
}

/// Copies of rows that carry descriptors (a non-enumerable symbol memo tag, frozen, sealed,
/// hidden string keys, getters, index keys) through object spread and rest, small and past
/// the inline literal capacity: hidden keys stay behind, copies are ordinary objects.
#[test]
fn spread_and_rest_copy_descriptor_rows() {
    check(
        "descriptor_spread",
        include_str!("data/js_descriptor_copies/spread.js"),
        include_str!("data/js_descriptor_copies/spread.out"),
    );
}

/// `JSON.stringify` of rows and arrays with descriptors or expandos that change nothing
/// serialized, beside the ones that do (own or inherited `toJSON`, accessors, hidden string
/// keys), and `JSON.parse` of a document wider than the key cache.
#[test]
fn json_skips_inert_descriptors() {
    check(
        "descriptor_json",
        include_str!("data/js_descriptor_copies/json.js"),
        include_str!("data/js_descriptor_copies/json.out"),
    );
}
