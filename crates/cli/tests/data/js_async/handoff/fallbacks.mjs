// RUN: %tiers %s
// RUN: --jit=on --jit-hotloop=4 %s
// RUN: --jit=on --gc-stress --jit-hotloop=4 %s
// RUN: --jit=on --jit-stress %s
// RUN: --jit=on --deopt-stress %s
// STDOUT-FILE: fallbacks.out
// Jobs handing over from compiled continuation to compiled continuation, with the cases a
// hand-over leaves to the job driver in the middle of the chain: a rejection arriving at
// the hot await, a thenable and an object returned (the driver promise adopts or holds
// them), and `Error().stack` taken inside a handed-over job. The log is the order in which
// everything completed: every hot round must repeat the first one.
let log = [];
const names = stack =>
    stack.split('\n').slice(1).map(line => (/at (?:async )?([\w$.#<>]+)/.exec(line) ?? [])[1])
        .filter(name => name === 'leaf' || name === 'parent').join('<');
const gate = () => {
    let open, fail;
    const promise = new Promise((resolve, reject) => { open = resolve; fail = reject; });
    return { promise, open, fail };
};
async function leaf(id, kind, first, second) {
    const a = await first.promise;
    const b = await second.promise;
    if (kind === 'stack') log.push(`${id}:stack:${names(new Error().stack)}`);
    if (kind === 'thenable') return { then(resolve) { log.push(`${id}:then`); resolve(a + b + 100); } };
    if (kind === 'object') return { value: a + b };
    return a + b;
}
async function parent(id, kind, first, second) {
    try {
        const value = await leaf(id, kind, first, second);
        log.push(`${id}:${typeof value === 'object' ? `object:${value.value}` : value}`);
        return value;
    } catch (error) {
        log.push(`${id}:caught:${error.message}:${names(new Error().stack)}`);
        return -1;
    }
}
const kinds = { 9: 'reject', 14: 'thenable', 19: 'object', 24: 'stack', 25: 'reject' };
async function round(n) {
    log = [];
    const firsts = [], seconds = [], results = [];
    for (let id = 0; id < n; id++) {
        const first = gate(), second = gate();
        firsts.push(first);
        seconds.push(second);
        results.push(parent(id, kinds[id] ?? 'plain', first, second));
    }
    for (const first of firsts) first.open(1);
    queueMicrotask(() => {
        for (let id = 0; id < n; id++) {
            if (kinds[id] === 'reject') seconds[id].fail(new Error(`boom${id}`));
            else seconds[id].open(id);
        }
    });
    const values = await Promise.all(results);
    return `${values.map(value => (typeof value === "object" ? "o" : value)).join(",")} ${log.join(" ")}`;
}
const expected = await round(32);
let same = 0;
const rounds = 400;
for (let i = 0; i < rounds; i++) {
    if ((await round(32)) === expected) same++;
}
console.log(expected);
console.log(same === rounds);
