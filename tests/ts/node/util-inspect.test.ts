// Oracle: `node --no-warnings util-inspect.test.ts` and `x2 util-inspect.test.ts` print the same stdout.
import * as util from "node:util";
console.log(util.inspect([1, 2], { showHidden: true }));
console.log(util.inspect([], { showHidden: true }));
console.log(util.inspect({ a: 1 }, { showHidden: true }));
console.log(util.inspect([1, 2]));
console.log(util.format("%o", { a: [1, { b: 2 }] }));
console.log(Object.keys(util.inspect.colors).length, util.inspect.colors.grey, util.styleText("grey", "g", { validateStream: false }));
