// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --baseline=off %s
// RUN: --jit=on --baseline=on %s
// STDOUT: 249500 true true true true
// STDOUT: tick,1,2,3,bad

function* values() {
    for (let i = 0; i < 500; i++) {
        const sent = yield i;
        if (sent !== undefined) throw Error("wrong implicit send");
    }
}
function* empty() {}
let total = 0;
for (const value of values()) total += value;
const g = values();
for (let i = 0; i < 500; i++) total += g.next().value;
const end = g.next();
const [a, b] = empty();
console.log(total, end.done, end.value === undefined, a === undefined, b === undefined);
async function* pieces() {
    yield 1;
    yield {then(resolve) { resolve(2); }};
    yield* [3];
    try { yield Promise.reject("bad"); } catch (e) { yield e; }
}
const events = [];
const iter = pieces();
const first = iter.next().then(x => events.push(x.value));
queueMicrotask(() => events.push("tick"));
first.then(async () => {
    for await (const x of iter) events.push(x);
    console.log(events.join(","));
});
