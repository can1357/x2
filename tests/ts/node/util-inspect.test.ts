// Oracle: `node --no-warnings util-inspect.test.ts` and `x2 util-inspect.test.ts` print the same stdout.
import * as util from "node:util";
console.log(util.inspect([1, 2], { showHidden: true }));
console.log(util.inspect([], { showHidden: true }));
console.log(util.inspect({ a: 1 }, { showHidden: true }));
console.log(util.inspect([1, 2]));
console.log(util.format("%o", { a: [1, { b: 2 }] }));
console.log(Object.keys(util.inspect.colors).length, util.inspect.colors.grey, util.styleText("grey", "g", { validateStream: false }));
const bytes = new ArrayBuffer(3);
new Uint8Array(bytes).set([1, 2, 255]);
const entries = new Map<unknown, unknown>([[1, { a: 1 }], ["k", [1, 2]]]).entries();
entries.next();
function* generator() {}
console.log(util.inspect(new WeakRef({})), util.inspect(new WeakMap()), util.inspect(new WeakSet()));
console.log(util.inspect(bytes), util.inspect(new DataView(bytes, 1)));
console.log(util.inspect(Promise.resolve({ x: [1] })), util.inspect(new Promise(() => {})));
console.log(util.inspect(entries), util.inspect(new Set([1]).values()), util.inspect(new Set([1]).entries()));
console.log(util.inspect(entries.next()), util.inspect([1][Symbol.iterator]()), util.inspect(generator()));
