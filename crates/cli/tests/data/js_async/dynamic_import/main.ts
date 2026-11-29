// RUN: %s
// STDOUT: before,slow start,after import(),slow end,done true
// STDOUT: rejected tla failed
// STDOUT: rejected tla failed
// STDERR: ../../empty.out

const log: string[] = (globalThis as any).log ??= [];
log.push("before");
const p = import("./slow.ts");
log.push("after import()");
const m = await p;
log.push("done " + m.done);
console.log(log.join(","));
for (let i = 0; i < 2; i++) {
    try { await import("./bad.ts"); } catch (e: any) { console.log("rejected", e.message); }
}
