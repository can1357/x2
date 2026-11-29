// RUN: --jit=off --baseline=off --gc-verify %s
// STDOUT: js_array_callbacks.out

import { set_threshold as $__x2_gc } from "py:gc";
$__x2_gc(1);

function check(cond, label) {
    if (!cond) { throw new Error("check failed: " + label); }
}

const holes = [1, , 3, 4] as any[];
let visits = "";
const mapped = holes.map((v, i, source) => {
    visits += i;
    if (i === 0) {
        delete source[2];
        source[3] = undefined;
        source.push(5);
    }
    return v === undefined ? 9 : v;
});
check(visits === "03" && mapped.length === 4, "map captures length and skips holes");
check(!(1 in mapped) && !(2 in mapped) && (3 in holes) && mapped[3] === 9,
      "holes differ from a present undefined");
let found = "";
holes.find((v, i) => { found += i; return false; });
check(found === "01234", "find visits holes");

const evolving = [10, 20, 30, 40];
const receiver = { total: 1 };
let seen = "";
evolving.forEach(function(this: any, value, index, source) {
    this.total += value;
    seen += index;
    if (index === 0) {
        source[1] = 5;
        source.length = 3;
    }
    if (index === 1) {
        source[2] = 6;
        source.push(7, 8);
    }
}, receiver);
check(seen === "0123" && receiver.total === 29, "forEach observes shrink, regrowth and thisArg");

const protoRead = [1, 2, 3];
let inherited = "";
protoRead.forEach((value, index, source) => {
    inherited += `${index}:${value};`;
    if (index === 0) {
        source.length = 1;
        Array.prototype[2] = 12;
    }
});
delete Array.prototype[2];
check(inherited === "0:1;2:12;", "inheritance after shrinking");

const some = [0, 1, 2];
check(!some.some((value, i, a) => { a.length = 1; return i !== 0; }), "some skips truncated slots");
const every = [1, 2, 3];
check(every.every((value, i, a) => { a.length = 1; return value === 1; }), "every skips truncated slots");
const find = [0, 1, 2];
check(find.findIndex((value, i, a) => {
    if (i === 0) { a.length = 0; }
    return value === undefined;
}) === 1, "findIndex visits truncated slots");
const right = [1, 2, 3];
check(right.reduceRight((acc, v, i, a) => {
    a.length = 1;
    return acc + v;
}, 0) === 4, "reduceRight live indices and accumulator");
check([, , 5, 6].reduce((acc, value) => acc + value) === 11, "reduce searches for initial value");

const held = [{ token: "survivor" }];
const result = held.filter((value) => {
    held.length = 0;
    for (let i = 0; i < 32; i++) {
        check({ temp: `item=${i}` }.temp.length > 4, "allocate in callback");
    }
    return true;
});
check(result[0].token === "survivor", "filter roots values removed by callback");

const coercion = [1, 2, 3, 4];
const removed = coercion.splice({ valueOf() { coercion.length = 2; return 1; } } as any, 2, 90);
check(removed.length === 2 && removed[0] === 2 && !(1 in removed), "splice captures pre-coercion length");
check(coercion.length === 3 && coercion[1] === 90 && !(2 in coercion), "splice move after coercion");
console.log("array callbacks ok");
