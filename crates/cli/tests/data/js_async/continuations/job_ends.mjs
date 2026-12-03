// RUN: %tiers %s
// RUN: --jit=on --jit-hotloop=3 --gc-verify %s
// RUN: --jit=on --gc-stress %s
// RUN: --jit=on --jit-stress %s
// STDOUT-FILE: job_ends.out
import { AsyncLocalStorage } from 'node:async_hooks';

// Jobs that resume an async function and end at its next `await` or its `return`, hot enough
// for the ending to run from compiled continuations: pending and settled promises,
// thenables, primitives and objects awaited; primitives, objects, thenables and promises
// returned; rejections thrown into a suspended function and caught late; one promise with
// two awaiters; `Promise.race` over async calls; `AsyncLocalStorage.run` around awaits.
// Every round must log exactly what the first one did.
const context = new AsyncLocalStorage();
let log = [];
const note = tag => log.push(`${tag}@${context.getStore()}`);
const show = value =>
    typeof value === 'object' && value ? JSON.stringify(value) : String(value);
const thenable = value => ({ then(ok) { note(`then:${value}`); ok(value); } });
const gate = () => {
    let open;
    const promise = new Promise(resolve => { open = resolve; });
    return { promise, open };
};
async function awaits(kind, first, second) {
    const a = await first.promise;
    note(`${kind}:a:${a}`);
    let b;
    switch (kind) {
        case 'pending': b = await second.promise; break;
        case 'settled': b = await Promise.resolve('settled'); break;
        case 'thenable': b = await thenable('thenable'); break;
        case 'primitive': b = await 7; break;
        case 'object': b = await { plain: 1 }; break;
        case 'rejected':
            try { b = await Promise.reject(new Error('rejected')); } catch (error) { b = `caught ${error.message}`; }
            break;
        default:
            try { b = await second.promise.then(() => { throw new Error('late'); }); } catch (error) { b = `caught ${error.message}`; }
    }
    note(`${kind}:b:${show(b)}`);
    return b;
}
async function returns(kind, first) {
    await first.promise;
    note(`returns:${kind}`);
    switch (kind) {
        case 'number': return 1;
        case 'nothing': return;
        case 'object': return { kind };
        case 'thenable': return thenable(kind);
        case 'promise': return Promise.resolve(kind);
        default: throw new Error(kind);
    }
}
async function outer(kind, first) {
    try {
        const value = await returns(kind, first);
        note(`outer:${show(value)}`);
        return value;
    } catch (error) {
        note(`outer-caught:${error.message}`);
        return 'recovered';
    }
}
async function scoped(tag, first) {
    await first.promise;
    const inner = await context.run(`${tag}.inner`, async () => {
        await null;
        note('inside');
        return context.getStore();
    });
    note(`after:${inner}`);
}
async function round() {
    log = [];
    const first = gate();
    const second = gate();
    for (const kind of ['pending', 'settled', 'thenable', 'primitive', 'object', 'rejected', 'late']) {
        context.run(kind, () => { awaits(kind, first, second).then(value => note(`done:${show(value)}`)); });
    }
    const outcomes = [];
    for (const kind of ['number', 'nothing', 'object', 'thenable', 'promise', 'throw']) {
        context.run(kind, () => { outcomes.push(outer(kind, first)); });
    }
    const shared = context.run('shared', () => returns('number', first));
    for (const tag of ['x', 'y']) {
        context.run(tag, () => { (async () => note(`shared:${await shared}`))(); });
    }
    context.run('race', () => {
        Promise.race([returns('object', first), returns('number', second.promise ? first : second)])
            .then(value => note(`race:${show(value)}`));
    });
    context.run('scoped', () => { scoped('scoped', first); });
    context.run('mt', () => queueMicrotask(() => note('microtask')));
    first.open('go');
    queueMicrotask(() => second.open('second'));
    await new Promise(resolve => setTimeout(resolve, 0));
    note(`all:${show(await Promise.all(outcomes))}`);
    return log.join(' ');
}
const expected = await round();
let same = 0;
const rounds = 600;
for (let i = 0; i < rounds; i++) {
    if ((await round()) === expected) same++;
}
console.log(expected);
console.log(same === rounds);
