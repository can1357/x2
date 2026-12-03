// RUN: %tiers %s
// RUN: --jit=on --jit-hotloop=4 %s
// RUN: --jit=on --gc-stress --jit-hotloop=4 %s
// RUN: --jit=on --jit-stress %s
// RUN: --jit=on --deopt-stress %s
// STDOUT-FILE: shared.out
// An await's reaction carries its coroutine, and a job that ends may hand its promise's
// reaction straight to the next frame. The cases in the middle of a hot chain where that
// reaction is not alone or not what it seems: a promise both awaited and `then`-ed (either
// order), awaited by two coroutines, awaited twice by one, resolved with a thenable or
// with another promise, rejected, and a driver promise that is `then`-ed before or after
// its awaiter subscribes. The log is the order in which everything completed: every hot
// round must repeat the first one.
let log = [];
const gate = () => {
    let open, fail;
    const promise = new Promise((resolve, reject) => { open = resolve; fail = reject; });
    return { promise, open, fail };
};
async function leaf(id, p) {
    const v = await p;
    return v + id;
}
async function twice(id, p) {
    const a = await p;
    const b = await p;
    return a + b + id;
}
async function waiter(id, d) {
    const v = await d;
    log.push(`${id}:waited:${v}`);
    return v;
}
async function parent(id, kind, p) {
    try {
        let value;
        if (kind === 'thenAwait') {
            p.then(v => log.push(`${id}:then:${v}`));
            value = await leaf(id, p);
        } else if (kind === 'awaitThen') {
            const d = leaf(id, p);
            p.then(v => log.push(`${id}:then:${v}`));
            value = await d;
        } else if (kind === 'shared') {
            const a = leaf(id, p), b = leaf(id + 100, p);
            value = (await a) + (await b);
        } else if (kind === 'twice') {
            value = await twice(id, p);
        } else if (kind === 'driverThen') {
            const d = leaf(id, p);
            d.then(v => log.push(`${id}:driver:${v}`));
            value = await d;
        } else if (kind === 'driverAwaitThen') {
            const d = leaf(id, p);
            const w = waiter(id, d);
            d.then(v => log.push(`${id}:driver:${v}`));
            value = (await w) + (await d);
        } else {
            value = await leaf(id, p);
        }
        log.push(`${id}:${value}`);
        return value;
    } catch (error) {
        log.push(`${id}:caught:${error.message}`);
        return -1;
    }
}
const kinds = {
    3: 'thenAwait', 5: 'awaitThen', 8: 'shared', 11: 'twice', 13: 'thenable', 16: 'promise',
    19: 'reject', 21: 'driverThen', 24: 'driverAwaitThen', 27: 'thenable', 28: 'twice', 29: 'shared',
};
async function round(n) {
    log = [];
    const gates = [], results = [];
    for (let id = 0; id < n; id++) {
        const g = gate();
        gates.push(g);
        results.push(parent(id, kinds[id] ?? 'plain', g.promise));
    }
    for (let id = 0; id < n; id++) {
        const kind = kinds[id];
        if (kind === 'thenable') gates[id].open({ then(resolve) { log.push(`${id}:adopt`); resolve(id * 2); } });
        else if (kind === 'promise') gates[id].open(Promise.resolve(id * 3));
        else if (kind === 'reject') gates[id].fail(new Error(`boom${id}`));
        else gates[id].open(1);
    }
    const values = await Promise.all(results);
    return `${values.join(",")} ${log.join(" ")}`;
}
const expected = await round(32);
let same = 0;
const rounds = 400;
for (let i = 0; i < rounds; i++) {
    if ((await round(32)) === expected) same++;
}
console.log(expected);
console.log(same === rounds);
