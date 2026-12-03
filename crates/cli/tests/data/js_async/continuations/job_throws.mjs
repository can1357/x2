// RUN: %tiers %s
// RUN: --jit=on --gc-stress %s
// RUN: --jit=on --jit-stress %s
// RUN: --jit=on --deopt-stress %s
// STDOUT-FILE: job_throws.out
// Jobs that end in compiled continuations and hand over to the next job: a rejection
// arriving at such an await is thrown into the function, caught there or by its awaiting
// caller; `Error().stack` taken right after a hand-over names the resumed function and its
// async callers. Every round must log what the first one did.
let log = [];
const names = stack =>
    stack.split('\n').slice(1).map(line => (/at (?:async )?([\w$.#<>]+)/.exec(line) ?? [])[1])
        .filter(name => name && !name.includes('/') && name !== 'processTicksAndRejections').slice(0, 3).join('<');
const gate = () => {
    let open, fail;
    const promise = new Promise((resolve, reject) => { open = resolve; fail = reject; });
    return { promise, open, fail };
};
async function leaf(tag, first, second) {
    const a = await first.promise;
    try {
        const b = await second.promise;
        log.push(`${tag}:ok:${a}:${b}`);
        return b;
    } catch (error) {
        log.push(`${tag}:caught:${error.message}`);
        if (tag === 'rethrow') throw error;
        return 'recovered';
    }
}
async function middle(tag, first, second) {
    const value = await leaf(tag, first, second);
    log.push(`${tag}:middle:${value}:${names(new Error().stack)}`);
    return value;
}
async function top(tag, first, second) {
    try {
        const value = await middle(tag, first, second);
        log.push(`${tag}:top:${value}:${names(new Error().stack)}`);
    } catch (error) {
        log.push(`${tag}:top-caught:${error.message}:${names(new Error().stack)}`);
    }
}
async function round() {
    log = [];
    const first = gate(), good = gate(), bad = gate();
    top('plain', first, good);
    top('catch', first, bad);
    top('rethrow', first, bad);
    top('plain2', first, good);
    first.open(1);
    queueMicrotask(() => { bad.fail(new Error('boom')); good.open(2); });
    await new Promise(resolve => setTimeout(resolve, 0));
    return log.join(' ');
}
const expected = await round();
let same = 0;
const rounds = 700;
for (let i = 0; i < rounds; i++) {
    if ((await round()) === expected) same++;
}
console.log(expected);
console.log(same === rounds);
