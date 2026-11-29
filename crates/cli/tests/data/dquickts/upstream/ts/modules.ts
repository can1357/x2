// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --jit-hotloop=4 %s
// STDOUT: ../../../ok.out
// Ported from dquickts tests/test_typescript.ts (test_modules) at 6a051e88d97c; see ../LICENSE.
// The test functions are unchanged.
import { assert } from "../assert.js";

async function test_modules() {
    /* import elision across files: see tests/ts_modules/main.ts. A dynamic
       import so that the module loading is part of the test. */
    const m = await import("./ts_modules/main.js");
    const r = m.results();
    /* types.ts and widget.ts are only used as types: not loaded */
    assert(r.log, "lib,mixed,side");
    assert(r.norm, "7:5");
    assert(r.flags, 3);
    assert(r.dir, "2DownL");
    assert(r.dist, 5);
    assert(r.origin, true);
    assert(r.thing, 5);
    assert(r.used, 43);
    assert(r.ext, "ext/mts");
    assert(r.w, true);
}

await test_modules();
console.log("ok");
