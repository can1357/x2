// RUN: --jit=off --baseline=off %s
// RUN: --baseline=always %s
// RUN: --jit=on --jit-hotloop=4 %s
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
// STDOUT: 2 id true true 4
console.log(keys[0], keys[1], keys[2] === a, keys[3] === b, keys.length);
const spread = { ...tagged }, clone = structuredClone(tagged);
// STDOUT: 200 200 8 undefined 200 undefined {"2":2,"id":200}
console.log(plain.id, tagged.id, spread[b], spread[a], clone.id, clone[b], JSON.stringify(tagged));
delete tagged[a]; tagged[a] = 9;
const symbols = Object.getOwnPropertySymbols(tagged);
// STDOUT: true true 9
console.log(symbols[0] === b, symbols[1] === a, tagged[a]);
Object.defineProperty(tagged, "id", { get() { return this[b] }, set(n) { this[b] = n * 2 } });
// STDOUT: 18 201 true
console.log(step(tagged), step(plain), Object.getOwnPropertyDescriptor(tagged, "id").get !== undefined);
