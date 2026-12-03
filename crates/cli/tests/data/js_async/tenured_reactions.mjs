// RUN: --jit=off --baseline=off --gc-stress %s
// RUN: --jit=on --jit-hotloop=3 --gc-verify %s
// RUN: %s
// STDOUT: 499500 1000 500

// Reactions stored into promises that survived a full collection: the stores into the old
// objects must be remembered, or the next young collection loses the handlers, the derived
// promises and the awaiting frames.
const resolvers = [];
const sources = [];
for (let i = 0; i < 1000; i++) sources.push(new Promise(resolve => resolvers.push(resolve)));
Bun.gc(true);
let sum = 0, settled = 0, cleaned = 0;
async function waiter(p) {
    const v = await p;
    sum += v;
    settled++;
}
for (let i = 0; i < 1000; i++) {
    const p = sources[i];
    if (i % 3 === 0) waiter(p);
    else if (i % 3 === 1) p.then(v => { sum += v; settled++; });
    else p.finally(() => ({ i })).then(v => { sum += v; settled++; });
    if (i % 2 === 0) p.finally(() => { cleaned++; }).catch(() => {});
}
let junk = [];
for (let i = 0; i < 20000; i++) junk = [{ i }, junk.length];
for (let i = 0; i < 1000; i++) resolvers[i](i);
await new Promise(resolve => setTimeout(resolve, 0));
console.log(sum, settled, cleaned);
