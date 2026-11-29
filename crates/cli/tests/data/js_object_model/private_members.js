// RUN: %tiers %s
// STDOUT-FILE: private_members.out
// Private reads, getters, writes and declarations from warm call sites: the cached
// call answers reads inline and enters getter frames, so every miss must still raise.
const log = [];
const attempt = (label, f) => {
  try { log.push(`${label}: ${f()}`); } catch (e) { log.push(`${label}: ${e.constructor.name}`); }
};

function makeClass(tag) {
  return class Box {
    #value; #hits = 0;
    static #made = 0;
    constructor(value) { this.#value = value; Box.#made++; }
    get #doubled() { this.#hits++; return this.#value * 2; }
    get #constant() { return tag; }
    get #failing() { throw new RangeError("getter " + tag); }
    set #setter(v) { this.#value = v + 1; }
    get #pair() { return this.#value; }
    set #pair(v) { this.#value = v * 10; }
    #method() { return this.#value + 1; }
    static get #count() { return Box.#made; }
    doubled() { return this.#doubled; }
    constant() { return this.#constant; }
    failing() { return this.#failing; }
    write(v) { this.#setter = v; return this.#value; }
    pair(v) { this.#pair = v; return this.#pair; }
    readOnlyGetter() { this.#doubled = 1; }
    writeMethod() { this.#method = null; }
    method() { return this.#method(); }
    hits() { return this.#hits; }
    static count() { return Box.#count; }
    static has(o) { return #value in o; }
    static hasMethod(o) { return #method in o; }
    static read(o) { return o.#value; }
    static readDoubled(o) { return o.#doubled; }
  };
}

const A = makeClass("a");
const B = makeClass("b");
let sum = 0;
const boxes = [];
for (let i = 0; i < 300; i++) boxes.push(new A(i));
for (let round = 0; round < 3; round++) {
  for (const box of boxes) sum += box.doubled() + box.method();
}
log.push(`sum ${sum} hits ${boxes[7].hits()} count ${A.count()}`);

const b = new B(5);
let constants = "";
for (let i = 0; i < 200; i++) constants = boxes[i].constant() + b.constant();
log.push(`constants ${constants}`);

let failures = 0;
for (let i = 0; i < 200; i++) {
  try { boxes[i].failing(); } catch (e) { if (e instanceof RangeError && e.message === "getter a") failures++; }
}
log.push(`failing getter ${failures}`);

let written = 0;
for (let i = 0; i < 200; i++) written += boxes[i].write(i) + boxes[i].pair(i);
log.push(`written ${written}`);

// One warm site sees a receiver without the brand, a foreign brand and a primitive.
const strangers = [{}, b, new Proxy(boxes[0], {}), 1];
for (const stranger of strangers) {
  attempt("doubled stranger", () => A.readDoubled(stranger));
  attempt("read stranger", () => A.read(stranger));
}
for (let i = 0; i < 200; i++) A.readDoubled(boxes[i]);
attempt("doubled after warm", () => A.readDoubled(strangers[0]));
attempt("getter-only write", () => boxes[1].readOnlyGetter());
attempt("method write", () => boxes[1].writeMethod());

let brands = 0;
for (let i = 0; i < 200; i++) {
  brands += A.has(boxes[i]) + A.hasMethod(boxes[i]) + A.has(b) + B.has(b) + A.has(strangers[2]);
}
log.push(`brands ${brands}`);

// Return override: declarations land on an existing object once per brand.
class Base { constructor(o) { return o; } }
class Stamp extends Base {
  #stamp = "s";
  get #view() { return this.#stamp + "!"; }
  static view(o) { return o.#view; }
  static stamp(o) { return #stamp in o; }
}
const target = {};
for (let i = 0; i < 3; i++) attempt(`stamp ${i}`, () => (new Stamp(target), Stamp.view(target)));
const frozen = Object.freeze({});
attempt("stamp frozen", () => (new Stamp(frozen), Stamp.view(frozen)));
log.push(`stamped ${Stamp.stamp(target)} ${Stamp.stamp({})}`);

console.log(log.join("\n"));
