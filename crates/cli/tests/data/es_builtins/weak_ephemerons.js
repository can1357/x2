// RUN: %tiers %s
// STDOUT-FILE: weak_ephemerons.bun.out
// A WeakMap or WeakSet entry, like a private name of an instance, keeps its value exactly
// while its key lives, including chains of keys reached only through other entries' values.
const gc = globalThis.Bun ? () => Bun.gc(true) : (await import("py:gc")).collect;

const map = new WeakMap();
const set = new WeakSet();
const refs = [];
function fill(keys) {
  for (let i = 0; i < 4; i++) {
    const key = { i };
    const value = { v: i, key };
    map.set(key, value);
    set.add(key);
    refs.push([new WeakRef(key), new WeakRef(value)]);
    keys.push(key);
  }
}
const keys = [];
fill(keys);
gc();
console.log("live keys keep values", refs.map(([key, value]) => map.get(key.deref()) === value.deref() && set.has(key.deref())).join());
keys.length = 2;
gc();
console.log("dead keys free values", refs.map(([key, value]) => `${key.deref() !== undefined}/${value.deref() !== undefined}`).join());

function chain(length) {
  const links = new WeakMap();
  const first = {};
  let key = first;
  let last;
  for (let i = 0; i < length; i++) {
    const next = {};
    last = { i, next };
    links.set(key, last);
    key = next;
  }
  return { links, first, last: new WeakRef(last) };
}
const linked = chain(3000);
gc();
let count = 0;
for (let key = linked.first; linked.links.has(key); key = linked.links.get(key).next) count++;
console.log("chain", count, linked.last.deref()?.i);
linked.first = null;
gc();
console.log("chain freed", linked.last.deref());

class Node {
  #next;
  #index;
  constructor(index, next) {
    this.#index = index;
    this.#next = next;
  }
  get next() {
    return this.#next;
  }
  get index() {
    return this.#index;
  }
}
class Tagged extends Node {
  #tag;
  constructor(index, next) {
    super(index, next);
    this.#tag = { tag: index };
  }
  get tag() {
    return this.#tag.tag;
  }
}
function list(length) {
  let head;
  for (let i = length - 1; i >= 0; i--) head = i % 2 ? new Tagged(i, head) : new Node(i, head);
  return { head };
}
const nodes = list(3000);
gc();
let sum = 0;
let tags = 0;
for (let node = nodes.head; node; node = node.next) {
  sum += node.index;
  if (node instanceof Tagged) tags += node.tag;
}
console.log("private chain", sum, tags);
