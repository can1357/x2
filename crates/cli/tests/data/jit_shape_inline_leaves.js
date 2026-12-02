// Inlined callees whose instructions used to end the caller's recording with "generic
// instruction in an inlined frame": a symbol-keyed cache miss and add on a class instance,
// `Array.prototype.at` past either end, `Object.is` through a field, a non-global `exec`,
// and `lastIndex` stores and loads around global and sticky steps.
const kCache = Symbol("cache");
class Node {
  constructor(id) { this.id = id; }
}
function cached(node) {
  let cache = node[kCache];
  if (!cache) { cache = { hits: 0 }; node[kCache] = cache; }
  return ++cache.hits;
}
function last(items) {
  const item = items.at(-1);
  return item === undefined ? -1 : item.v;
}
function past(items) {
  return items.at(items.length) === undefined ? 1 : 0;
}
class Signal {
  constructor(value) { this.value = value; this.equals = Object.is; this.writes = 0; }
  write(value) {
    if (this.equals(this.value, value)) return;
    this.value = value;
    this.writes++;
  }
}
const RULE = /^ {0,3}([-*_])[ \t]*(?:\1[ \t]*){2,}$/;
function rule(line) {
  const match = RULE.exec(line);
  return match ? match[1].charCodeAt(0) : 0;
}
const SCHEME = /https?:\/\/|www\./g;
const OPENER = / {0,3}(\$\$)[ \t]*\n/y;
class Stops {
  #src;
  #scheme = -1;
  #end = -1;
  constructor(src) { this.#src = src; }
  schemeFrom(from) {
    if (this.#scheme < from) {
      SCHEME.lastIndex = from;
      const match = SCHEME.exec(this.#src);
      this.#scheme = match ? match.index : Infinity;
      this.#end = match ? SCHEME.lastIndex : Infinity;
    }
    return this.#end === Infinity ? -1 : this.#scheme;
  }
  opener(from) {
    OPENER.lastIndex = from;
    return OPENER.test(this.#src) ? OPENER.lastIndex - from : 0;
  }
}

function run(n) {
  const nodes = [];
  for (let i = 0; i < 13; i++) nodes.push(new Node(i));
  const lists = [[], [{ v: 3 }], [{ v: 1 }, { v: 4 }]];
  const signal = new Signal(0);
  const lines = ["---", "* * *", "text", " _ _ _", "-- -"];
  const src = "see http://a.b and www.c.d or https://e.f; $$\nx\n$$\n ".repeat(4);
  const stops = new Stops(src);
  let hits = 0, at = 0, rules = 0, schemes = 0, openers = 0;
  for (let i = 0; i < n; i++) {
    hits += cached(nodes[i % 13]);
    at += last(lists[i % 3]) + past(lists[i % 3]);
    signal.write(i >> 3);
    rules += rule(lines[i % 5]);
    schemes += stops.schemeFrom(i % src.length);
    openers += stops.opener(i % src.length);
  }
  return [hits, at, signal.writes, rules, schemes, openers].join(" ");
}
let out = "";
for (let k = 0; k < 6; k++) out = run(3000);
console.log(out);
