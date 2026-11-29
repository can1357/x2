// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --jit-hotloop=4 %s
// STDOUT: ../../../ok.out
// x2-authored focused fixture, not from upstream: `await using` declarations at run time.
// It uses the upstream assertion helpers in ../assert.js (see ../LICENSE).
import { assert, assertArrayEquals } from "../assert.js";

var log = [];

function asyncRes(name) {
    return {
        async [Symbol.asyncDispose]() {
            log.push("start " + name);
            await null;
            log.push("end " + name);
        }
    };
}

function syncRes(name) {
    return { [Symbol.dispose]() { log.push("sync " + name); } };
}

/* the function settles after its disposals, each awaited before the next one */
async function basic() {
    await using a = asyncRes("a");
    await using b = asyncRes("b");
    log.push("body");
    return "value";
}
var p = basic();
log.push("caller");
assert(await p, "value");
assertArrayEquals(log, ["body", "start b", "caller", "end b", "start a", "end a"]);

/* mixed with 'using' and a Symbol.dispose fallback: reverse order */
log = [];
async function mixed() {
    await using a = asyncRes("a");
    using s = syncRes("s");
    await using f = syncRes("fallback");
    log.push("body");
}
await mixed();
assertArrayEquals(log, ["body", "sync fallback", "sync s", "start a", "end a"]);

/* async methods and arrows */
log = [];
var obj = { async run() { await using r = asyncRes("method"); log.push("in"); return 1; } };
assert(await obj.run(), 1);
await (async () => { await using r = asyncRes("arrow"); })();
assertArrayEquals(log, ["in", "start method", "end method", "start arrow", "end arrow"]);

/* an early return from an async generator (for await ... break) awaits the disposal */
log = [];
async function* gen() {
    await using g = asyncRes("gen");
    yield 1;
    yield 2;
}
for await (const v of gen()) {
    log.push("v" + v);
    break;
}
assertArrayEquals(log, ["v1", "start gen", "end gen"]);

/* the disposal of a block completes before the code after the block */
log = [];
async function block() {
    {
        await using b = asyncRes("block");
        log.push("inside");
    }
    log.push("after");
}
await block();
assertArrayEquals(log, ["inside", "start block", "end block", "after"]);

/* null and undefined: nothing to dispose, the function still completes */
assert(await (async () => { await using n = null, u = undefined; return 7; })(), 7);

console.log("ok");
