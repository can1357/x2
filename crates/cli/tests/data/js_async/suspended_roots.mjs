// RUN: --jit=off --baseline=off --gc-stress %s
// RUN: --jit=on --jit-hotloop=3 --gc-verify %s
// STDOUT: 42,44 2

function sum(...args) {
    return args.reduce((n, item) => n + item.value, 0);
}
let cleaned = 0;
async function worker(gate) {
    const kept = { value: 40 };
    await 0;
    try {
        // Unlike the first await, this one must retain the partially built call.
        return sum({ value: 1 }, kept, { value: await gate });
    } catch (error) {
        return error.value + kept.value;
    } finally {
        await 0;
        cleaned++;
    }
}
let resolve, reject;
const ok = worker(new Promise(r => resolve = r));
const bad = worker(new Promise((_, r) => reject = r));
await 0;
Bun.gc(true);
resolve(1);
reject({ value: 4 });
console.log((await Promise.all([ok, bad])).join(','), cleaned);
