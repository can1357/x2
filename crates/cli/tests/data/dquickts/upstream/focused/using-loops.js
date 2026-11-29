// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --jit-hotloop=4 %s
// STDOUT: ../../../ok.out
// x2-authored focused fixture, not from upstream: `using` in loops, one disposal per
// iteration, including loops hot enough for the JIT. It uses the upstream assertion helpers
// in ../assert.js (see ../LICENSE).
import { assert, assertArrayEquals } from "../assert.js";

var log = [];

function res(name) {
    return { name, [Symbol.dispose]() { log.push("dispose " + name); } };
}

/* for-of: disposed after each body, before the next value */
for (using it of [res("i0"), res("i1"), res("i2")])
    log.push("body " + it.name);
assertArrayEquals(log, ["body i0", "dispose i0", "body i1", "dispose i1", "body i2", "dispose i2"]);

/* continue, break and return dispose the current iteration's resource */
log = [];
for (using it of [res("c0"), res("c1"), res("c2")]) {
    if (it.name == "c0")
        continue;
    if (it.name == "c2")
        break;
    log.push("body " + it.name);
}
log.push("after");
assertArrayEquals(log, ["dispose c0", "body c1", "dispose c1", "dispose c2", "after"]);
log = [];
function firstNamed(name) {
    for (using it of [res("r0"), res("r1"), res("r2")]) {
        if (it.name == name)
            return it.name;
    }
}
assert(firstNamed("r1"), "r1");
assertArrayEquals(log, ["dispose r0", "dispose r1"]);

/* for (;;): the head resource is disposed once, when the loop ends */
log = [];
var n = 0;
for (using h = res("head"); n < 3; n++)
    log.push("it" + n);
assertArrayEquals(log, ["it0", "it1", "it2", "dispose head"]);

/* a block in a while body: one disposal per iteration */
log = [];
n = 0;
while (n < 3) {
    using w = res("w" + n);
    n++;
}
assertArrayEquals(log, ["dispose w0", "dispose w1", "dispose w2"]);

/* nested loops and a labelled continue: inner then outer */
log = [];
outer: for (using o of [res("o0"), res("o1")]) {
    for (using i of [res(o.name + "i0"), res(o.name + "i1")]) {
        if (i.name == "o0i1")
            continue outer;
        log.push("body " + i.name);
    }
}
assertArrayEquals(log, ["body o0i0", "dispose o0i0", "dispose o0i1", "dispose o0",
                        "body o1i0", "dispose o1i0", "body o1i1", "dispose o1i1", "dispose o1"]);

/* each iteration has its own constant binding */
log = [];
var fns = [];
for (using v of [res("a"), res("b")])
    fns.push(() => v.name);
assert(fns[0]() + fns[1](), "ab");

/* hot loops: the disposal count is exact after the loops compile */
var disposed = 0;
var counter = { [Symbol.dispose]() { disposed++; } };
var sum = 0;
for (var i = 0; i < 1000; i++) {
    using c = counter;
    sum += i;
}
assert(disposed, 1000);
assert(sum, 499500);
var items = [];
for (i = 0; i < 1000; i++)
    items.push(counter);
for (using c of items)
    sum -= 1;
assert(disposed, 2000);
assert(sum, 498500);

/* for await and 'await using' in for-of: one awaited disposal per iteration */
log = [];
function asyncRes(name) {
    return {
        name,
        async [Symbol.asyncDispose]() {
            await null;
            log.push("async dispose " + name);
        }
    };
}
for (await using a of [asyncRes("a0"), asyncRes("a1")])
    log.push("body " + a.name);
async function* values() {
    yield res("g0");
    yield res("g1");
}
for await (using g of values())
    log.push("body " + g.name);
assertArrayEquals(log, ["body a0", "async dispose a0", "body a1", "async dispose a1",
                        "body g0", "dispose g0", "body g1", "dispose g1"]);

console.log("ok");
