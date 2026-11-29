// RUN: %tiers %s
// STDOUT: ../42.out

import { key, SymbolKey } from "./keys.js";
const same = Symbol.for("test");
const obj = { [key]: 40, [SymbolKey]() { return 2; } };
if (key !== same || key === SymbolKey || Symbol.keyFor(key) !== "test") throw new Error("identity");
if (typeof key !== "symbol" || String(SymbolKey) !== "Symbol(test)") throw new Error("symbol primitive");
if (Object.keys(obj).length !== 0 || !(key in obj) || !Object.hasOwn(obj, same)) throw new Error("symbol enumeration");
if (Object.getOwnPropertySymbols(obj)[1] !== SymbolKey) throw new Error("symbol reflection");
class Method {
    [SymbolKey]() { return 2; }
}
class Child extends Method {}
if (new Child()[SymbolKey]() !== 2) throw new Error("computed class method");
console.log(obj[same] + obj[SymbolKey]());
delete obj[key];
if (key in obj) throw new Error("symbol deletion");

function Receiver(value) { this.x = 1; return value; }
function total(value) {
    let sum = 0;
    for (let i = 0; i < 2000; i++) sum += new Receiver(value).x;
    return sum;
}
if (total({ x: 2 }) !== 4000 || total(0n) !== 2000 || total(key) !== 2000) {
    throw new Error("constructor result must distinguish boxed primitives from objects");
}
