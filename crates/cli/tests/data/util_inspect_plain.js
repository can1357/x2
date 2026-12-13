// RUN: %tiers %s
// STDOUT-FILE: util_inspect_plain.out
// util.inspect and util.format of plain data (the native formatter) and of the values and
// options that leave it for the TypeScript formatter: the output must match Node's.
const util = require("util");

const show = (label, text) => console.log(`${label}: ${JSON.stringify(text)}`);

const OBJ = { value: 12345, name: "abc", items: [1, 2.5, "x", null, true], nested: { a: 1 } };
show("obj", util.inspect(OBJ));
show("primitives", [util.inspect(1), util.inspect(-0), util.inspect(NaN), util.inspect(1e21), util.inspect(true), util.inspect(null), util.inspect(undefined)].join(" "));
show("strings", [util.inspect("a'b"), util.inspect("a'b\"c"), util.inspect("a'b\"c`d"), util.inspect("a'b\"c`${d}"), util.inspect("tab\there\n\x01\x7f\x9f\\")].join(" "));
show("unicode", util.inspect({ "é": "ünï", "日本": ["語"], s: "😀" }));
show("keys", util.inspect({ 2: "b", 1: "a", b: 1, "a-b": 2, _x: 3, $y: 4, "": 5, __proto__x: 6, 10: 7 }));
show("proto key", util.inspect(JSON.parse('{"__proto__": 1}')));
show("empty", util.inspect([{}, [], { a: {} }, [[]]]));
show("depth", util.inspect({ a: { b: { c: { d: { e: 1 } } } }, l: [[[[1]]]] }));
show("depth 0", util.inspect({ a: { b: 1 }, c: [1] }, { depth: 0 }));
show("depth null", util.inspect({ a: { b: { c: { d: { e: 1 } } } } }, { depth: null }));
show("depth inf", util.inspect({ a: { b: { c: { d: {} } } } }, { depth: Infinity }));
show("long", util.inspect({ alpha: "a".repeat(30), beta: "b".repeat(30), gamma: "c".repeat(30) }));
show("nested long", util.inspect({ x: { alpha: "a".repeat(30), beta: "b".repeat(30) }, y: [OBJ, OBJ] }));
show("multiline string", util.inspect({ text: "line one is here\nline two is here\nline three is long enough".repeat(2) }));
show("multiline top", util.inspect("a long string with a newline\n in the middle of it and more text to pass eighty columns"));
show("array 7", util.inspect([1, 2, 3, 4, 5, 6, 7]));
show("array 30", util.inspect(Array.from({ length: 30 }, (_, i) => i * 37)));
show("array 26 str", util.inspect(Array.from({ length: 26 }, (_, i) => String.fromCharCode(97 + i).repeat(i % 5 + 1))));
show("array mixed", util.inspect([1, "two", 3, "four", 5, 6, 7, 8, 9, 10, null, true]));
show("array 120", util.inspect(Array.from({ length: 120 }, (_, i) => i)));
show("array objects", util.inspect(Array.from({ length: 8 }, (_, i) => ({ i }))));
show("max array 3", util.inspect([1, 2, 3, 4, 5, 6, 7, 8], { maxArrayLength: 3 }));
show("max array 0", util.inspect([1, 2], { maxArrayLength: 0 }));
show("break 20", util.inspect(OBJ, { breakLength: 20 }));
show("break inf", util.inspect({ a: "x".repeat(100), b: [1, 2, 3] }, { breakLength: Infinity }));
show("compact 1", util.inspect(OBJ, { compact: 1 }));
show("compact false", util.inspect(OBJ, { compact: false }));
show("compact true", util.inspect(OBJ, { compact: true }));
show("sorted", util.inspect({ b: 1, a: 2 }, { sorted: true }));
show("colors", util.inspect({ a: 1, s: "x" }, { colors: true }));
show("numeric separator", util.inspect({ n: 1234567.891 }, { numericSeparator: true }));
show("legacy", util.inspect({ a: { b: { c: {} } } }, false, 0));
show("legacy options", util.inspect({ a: { b: { c: {} } } }, { depth: 0 }, undefined));
show("legacy colors", util.inspect({ a: 1 }, false, 0, true));
show("lengths", [util.inspect.length, util.format.length, util.formatWithOptions.length, util.format.name, util.formatWithOptions.name].join(" "));
show("circular", (() => { const a = { x: 1 }; a.self = a; return util.inspect(a); })());
show("shared", (() => { const s = { v: 1 }; return util.inspect({ a: s, b: s }); })());
show("custom", util.inspect({ a: { [util.inspect.custom]: () => "CUSTOM" } }));
show("class", util.inspect({ d: new Date(0), m: new Map([[1, 2]]), f() {} }));
show("null proto", util.inspect(Object.create(null)));
show("array prop", util.inspect(Object.assign([1, 2], { extra: true })));
show("bigint", util.inspect({ n: 10n }));

show("format", util.format("%s %d", "a", 42));
show("format obj", util.format("obj %s and %O then %o", OBJ, OBJ, 5));
show("format %s array", util.format("%s", [1, [2, [3]]]));
show("format %s nested", util.format("%s", { a: { b: 1 } }));
show("format trailing", util.format("x", OBJ, "y", 3, null));
show("format one", util.format("solo %s"));
show("format none", util.format());
show("format number first", util.format(1, 2, "x"));
show("format no string", util.format(OBJ, "y", [1]));
show("format %j", util.format("%j %j", 1, { a: 1 }));
show("format toString", util.format("%s", { toString() { return "TS"; } }));
show("format %%", util.format("100%% %s %", "x"));
show("format %d values", util.format("%d %d %d %i %f", true, null, undefined, 4.7, "2.5"));
show("formatWithOptions", util.formatWithOptions({ depth: 0 }, "%O", { a: { b: 1 } }));
show("formatWithOptions colors", util.formatWithOptions({ colors: true }, "%O", { a: 1 }));

util.inspect.defaultOptions.depth = 0;
show("default depth 0", util.inspect({ a: { b: 1 } }));
util.inspect.defaultOptions.depth = 2;
util.inspect.defaultOptions.breakLength = 30;
show("default break 30", util.inspect(OBJ));
util.inspect.defaultOptions.breakLength = 80;
Object.prototype[util.inspect.custom] = function () { return "PROTO"; };
show("proto custom", util.inspect({ a: 1 }));
delete Object.prototype[util.inspect.custom];
Object.defineProperty(Object.prototype, Symbol.toStringTag, { value: "Tagged", configurable: true });
show("object tag", util.inspect({ a: 1 }));
delete Object.prototype[Symbol.toStringTag];
show("after", util.inspect([{ a: 1 }]));

let total = 0;
for (let i = 0; i < 200; i++) total += util.inspect({ i, list: [i, i + 1] }).length + util.format("%s %d", "a", i).length;
show("loop", total);
