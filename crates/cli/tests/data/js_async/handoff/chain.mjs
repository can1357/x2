// RUN: %tiers %s
// RUN: --jit=on --jit-hotloop=4 %s
// RUN: --jit=on --gc-stress --jit-hotloop=4 %s
// RUN: --jit=on --jit-stress %s
// RUN: --jit=on --deopt-stress %s
// STDOUT-FILE: chain.out
// A chain of 10000 jobs whose compiled continuations end their own job and enter the next
// job's continuation directly: every job runs in the AsyncLocalStorage context of its own
// coroutine, a microtask queued mid-chain keeps its FIFO place, and a timer and an
// immediate scheduled mid-chain run only after the whole chain (both of its phases: jobs
// that end at a pending await, then jobs that end at a return).
import { AsyncLocalStorage } from 'node:async_hooks';
const als = new AsyncLocalStorage();
const gate = () => {
    let open;
    const promise = new Promise(resolve => { open = resolve; });
    return { promise, open };
};
let done = 0, resumed = 0, wrong = 0, order = [], fire = () => {};
async function worker(id, first, second, mid) {
    const a = await first.promise;
    if (als.getStore() !== id) wrong++;
    resumed++;
    if (id === mid) {
        setTimeout(() => fire('timeout'), 0);
        setImmediate(() => fire('immediate'));
        queueMicrotask(() => order.push(`microtask:${resumed}:${done}`));
    }
    const b = await second.promise;
    if (als.getStore() !== id) wrong++;
    done++;
    return a + b;
}
async function round(n) {
    done = 0; resumed = 0; wrong = 0; order = [];
    const fired = gate();
    let left = 2;
    fire = tag => {
        order.push(`${tag}:${resumed}:${done}`);
        if (--left === 0) fired.open();
    };
    const firsts = [], seconds = [], results = [];
    for (let id = 0; id < n; id++) {
        const first = gate(), second = gate();
        firsts.push(first);
        seconds.push(second);
        results.push(als.run(id, () => worker(id, first, second, n >> 1)));
    }
    for (const first of firsts) first.open(1);
    queueMicrotask(() => { for (const second of seconds) second.open(2); });
    const values = await Promise.all(results);
    await fired.promise;
    let sum = 0;
    for (const value of values) sum += value;
    return `${n}:${sum}:${wrong}:${als.getStore()}:${order.sort().join(',')}`;
}
const expected = await round(200);
let same = 0;
const rounds = 30;
for (let i = 0; i < rounds; i++) {
    if ((await round(200)) === expected) same++;
}
console.log(expected);
console.log(same === rounds);
console.log(await round(10000));
