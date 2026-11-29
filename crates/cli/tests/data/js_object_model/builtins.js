// RUN: --jit=off --baseline=off %s
// RUN: --baseline=always %s
// RUN: --jit=on --jit-hotloop=4 %s
// STDOUT-FILE: builtins.out
// Members x2 does not implement yet (other workstreams add them), and x2's own extensions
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
