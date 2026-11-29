// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --jit-hotloop=4 %s
// STDOUT: ../../../ok.out
// Ported from dquickts tests/test_typescript.ts (test_using) at 6a051e88d97c; see ../LICENSE.
// Adapted: std.evalScript("let using: number = 1; using + 1") runs inline with its completion value returned.
// Adapted: the assertSyntaxError sources are compile-error cases in dquickts_conformance.rs.
import { assert } from "../assert.js";

/* TypeScript 5.2 'using' and 'await using' declarations */
async function test_using() {
    const log: string[] = [];
    function res(name: string): Disposable {
        return { [Symbol.dispose]() { log.push(name); } };
    }
    function f(): number {
        using a: Disposable = res("a"), b: Disposable | null = null;
        using c = res("c") as Disposable;
        for (using x of [res("x")] as Disposable[])
            log.push("loop");
        return log.push("body");
    }
    assert(f(), 3);
    assert(log.join(), "loop,x,body,c,a");
    log.length = 0;
    await (async (): Promise<void> => {
        await using d: AsyncDisposable = {
            async [Symbol.asyncDispose](): Promise<void> { log.push("d"); },
        };
        using s = new DisposableStack();
        s.defer((): void => { log.push("s"); });
    })();
    assert(log.join(), "s,d");
    /* 'using' is still an identifier */
    /* std.evalScript completion value made explicit */
    assert((() => { let using: number = 1; return using + 1; })(), 2);
    /* assertSyntaxError(...): compile-error cases in dquickts_conformance.rs;
       "using x: Disposable = null;" needs a script goal (not ported) */
}

await test_using();
console.log("ok");
