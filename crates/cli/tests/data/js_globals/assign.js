// RUN: %tiers %s
// STDOUT-FILE: assign.node.out
// Oracle: node --no-warnings assign.js (Node 26.2): an assignment to a name no scope
// declares writes the global object in sloppy CommonJS code.

x = 5;
console.log(globalThis.x, typeof x);

globalThis.y = 1;
y = 2;
console.log(globalThis.y, y);

Object.defineProperty(globalThis, 'z', {
  configurable: true,
  get() { return 'g'; },
  set(v) { console.log('set z', v); },
});
z = 3;
console.log(z, globalThis.z);

console.log(typeof neverDeclared, typeof alsoMissing);

// A declared name keeps its own storage: the global object never sees it.
var declared = 'v';
let lexical = 'l';
function declaredFn() { return 'f'; }
console.log(globalThis.declared, declared, globalThis.lexical, lexical, typeof globalThis.declaredFn, declaredFn());

// Compound assignment and update expressions store through the same path.
compound = 1;
compound += 41;
console.log(compound, globalThis.compound);
updated = 1;
updated++;
console.log(updated, globalThis.updated);
globalThis.existing = 10;
existing += 5;
existing--;
console.log(existing, globalThis.existing);

// Destructuring targets.
[a1, ...rest] = [1, 2, 3];
console.log(a1, rest.length, globalThis.a1, globalThis.rest.length);
({ p, q = 7 } = { p: 2 });
console.log(p, q, globalThis.p, globalThis.q);
[[deep]] = [[9]];
console.log(deep, globalThis.deep);

// `for (x of …)` and `for (x in …)` heads.
for (head of [10, 20]) {}
console.log(head, globalThis.head);
for (key in { m: 1, n: 2 }) {}
console.log(key, globalThis.key);

// A sloppy function's body writes the global object too.
function sloppy() { inside = 4; }
sloppy();
console.log(inside, globalThis.inside);

// A refused store is silent in sloppy code.
Object.defineProperty(globalThis, 'readOnly', { value: 1, writable: false, configurable: true });
readOnly = 2;
console.log(globalThis.readOnly);
Object.defineProperty(globalThis, 'getterOnly', { configurable: true, get() { return 'only'; } });
getterOnly = 3;
console.log(globalThis.getterOnly);

// Deleting the property and assigning again recreates it.
delete globalThis.x;
x = 6;
console.log(globalThis.x, x);

// A hot loop keeps the compiled tiers on the store.
let sum = 0;
for (let i = 0; i < 50000; i++) {
  hot = i;
  sum += 1;
}
console.log(hot, sum, globalThis.hot);
