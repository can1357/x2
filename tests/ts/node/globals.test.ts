// Oracle: `node --no-warnings tests/ts/node/globals.test.ts` and `x2 tests/ts/node/globals.test.ts` print the same stdout.
// A `.test.ts` without ES module syntax is CommonJS in both engines, so its top level is sloppy: an
// assignment to a name no scope declares writes the global object, while a `"use strict"` function
// body and a class member throw `ReferenceError` for one.
const attempt = (f: () => unknown) => { try { f(); return "no error"; } catch { return "threw"; } };

implicitGlobal = 5;
console.log(globalThis.implicitGlobal, typeof implicitGlobal);

Object.defineProperty(globalThis, "handled", {
	configurable: true,
	get() { return "g"; },
	set(v) { console.log("setter ran", v); },
});
handled = 6;
console.log(handled, globalThis.handled);

for (element of [1, 2]) {}
console.log(element, globalThis.element);
[first, ...others] = [1, 2, 3];
console.log(first, others.length, globalThis.first);
count = 1;
count += 2;
console.log(count, globalThis.count);

function strictBody() { "use strict"; return attempt(() => { insideStrict = 1; }); }
console.log(strictBody(), typeof globalThis.insideStrict);

class Member { method() { return attempt(() => { insideClass = 1; }); } }
console.log(new Member().method(), typeof globalThis.insideClass);

const object = { method() { return attempt(() => { insideObjectMethod = 2; }); } };
console.log(object.method(), globalThis.insideObjectMethod);

let total = 0;
for (let i = 0; i < 20000; i++) { hot = i; total += 1; }
console.log(hot, total, globalThis.hot);
