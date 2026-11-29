// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --baseline=off --jit-hotloop=4 %s
// RUN: --baseline=always %s
// STDOUT: {"0/false":3000,"7/true":3000,"undefined/true":3000,"rejected:boom":3000,"rejected:undefined":3000} 3 2500

async function* count(n) { for (let i = 0; i < n; i++) yield i; }
async function* boom() { throw new Error("boom"); }
const pending = [];
for (let i = 0; i < 3000; i++) {
    const g = count(3);
    pending.push(g.next());
    pending.push(g.return(7));
    pending.push(count(2).return());
    pending.push(boom().next());
    pending.push(count(1).throw());
}
class Own { next() { return "own"; } }
let own = 0;
for (let i = 0; i < 3000; i++) {
    const g = i % 1000 === 999 ? new Own() : count(1);
    if (g.next() === "own") own++;
}
class Five extends Map { get(key) { return 5; } }
const maps = [new Map([[1, 2]]), new Five([[1, 2]])];
let found = 0;
for (let i = 0; i < 3000; i++) {
    const m = maps[i >= 2000 ? i & 1 : 0];
    if (m.has(1) && m.get(1) === 2) found++;
}
Promise.allSettled(pending).then(all => {
    const tally = {};
    for (const r of all) {
        const key = r.status === "fulfilled" ? `${r.value.value}/${r.value.done}` : `rejected:${r.reason && r.reason.message}`;
        tally[key] = (tally[key] || 0) + 1;
    }
    console.log(JSON.stringify(tally), own, found);
});
