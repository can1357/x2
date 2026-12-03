// RUN: %tiers %s
// RUN: --jit=on --jit-hotloop=3 --gc-verify %s
// RUN: --jit=off --baseline=off --gc-stress %s
// STDOUT-FILE: discarded.out
// `then` and `catch` as statements: nothing holds the promise they return, so none is made
// until something could tell. Everything observable stays: the handlers' microtask
// positions among other chains, their AsyncLocalStorage context, `then` lookups on what a
// handler returns, and the unhandled rejections of the promise nobody holds.
import { AsyncLocalStorage } from 'node:async_hooks';

const log = [];
const unhandled = [];
process.on('unhandledRejection', (reason, promise) => {
    unhandled.push(`${reason?.message ?? reason}:${promise instanceof Promise}`);
});
function deferred() {
    let resolve, reject;
    const promise = new Promise((a, b) => { resolve = a; reject = b; });
    return { promise, resolve, reject };
}
const turn = () => new Promise(resolve => setTimeout(resolve, 0));
const als = new AsyncLocalStorage();
async function flush(label) {
    await turn();
    await turn();
    console.log(`${label}: ${log.splice(0).join(' ')} | ${unhandled.splice(0).join(' ')}`);
}

// Discarded reactions between held chains of the same promise and of another one.
async function interleaved(label, settle, onCatch) {
    const d = deferred();
    const other = deferred();
    d.promise.then(() => log.push('a1')).then(() => log.push('a2')).then(() => log.push('a3'));
    d.promise.catch(onCatch);
    d.promise.then(value => { log.push(`t:${value}`); });
    d.promise.then(() => log.push('b1'), () => log.push('b1r')).then(() => log.push('b2')).then(() => log.push('b3'));
    als.run(label, () => {
        d.promise.then(() => { log.push(`als:${als.getStore()}`); }, () => { log.push(`alsr:${als.getStore()}`); });
    });
    void d.promise.catch(() => log.push('void'));
    other.promise.then(() => log.push('o1')).then(() => log.push('o2')).then(() => log.push('o3')).then(() => log.push('o4'));
    settle(d);
    other.resolve();
    await flush(label);
}
await interleaved('fulfilled', d => d.resolve(1), reason => { log.push(`c:${reason}`); });
await interleaved('rejected', d => d.reject(new Error('x')), reason => { log.push(`c:${reason.message}`); });
await interleaved('throws', d => d.reject(new Error('y')), () => { log.push('c'); throw new Error('thrown'); });
await interleaved('returns rejected', d => d.reject(new Error('z')), () => {
    log.push('c');
    return Promise.reject(new Error('returned'));
});
await interleaved('returns thenable', d => d.reject(new Error('w')), () => {
    log.push('c');
    return { then(resolve) { log.push('then-call'); resolve(1); } };
});
await interleaved('reads then', d => d.reject(new Error('v')), () => {
    log.push('c');
    return { get then() { log.push('then-read'); return undefined; } };
});
await interleaved('throwing then', d => d.reject(new Error('u')), () => {
    log.push('c');
    return { get then() { log.push('then-read'); throw new Error('getter'); } };
});
const late = deferred();
await interleaved('returns pending', d => d.reject(new Error('s')), () => {
    log.push('c');
    return late.promise;
});
late.reject(new Error('late'));
await flush('late');

// Settled receivers.
Promise.resolve(1).catch(() => log.push('never'));
Promise.resolve(2).then(value => { log.push(`settled:${value}`); });
Promise.reject(new Error('r1')).catch(reason => { log.push(`settled:${reason.message}`); });
Promise.reject(new Error('r2')).then(value => { log.push(`never:${value}`); });
await flush('settled');

// One site, receivers that must keep the generic call: a subclass, an own `then`, a
// patched prototype.
class Loud extends Promise {
    then(ok, fail) { log.push('loud'); return super.then(ok, fail); }
}
const nativeThen = Promise.prototype.then;
function attach(promise) {
    promise.catch(reason => { log.push(`caught:${reason}`); });
}
const receivers = [];
for (let i = 0; i < 40; i++) {
    const d = i % 10 === 3 ? (() => {
        let resolve, reject;
        const promise = new Loud((a, b) => { resolve = a; reject = b; });
        return { promise, resolve, reject };
    })() : deferred();
    if (i % 10 === 5) d.promise.then = function (ok, fail) { log.push('own'); return nativeThen.call(this, ok, fail); };
    if (i === 30) Promise.prototype.then = function (ok, fail) { log.push('patched'); return nativeThen.call(this, ok, fail); };
    attach(d.promise);
    if (i === 32) Promise.prototype.then = nativeThen;
    receivers.push(d);
}
receivers.forEach((d, i) => (i % 4 === 0 ? d.reject(i) : d.resolve(i)));
await flush('receivers');

// A hot loop of both statements: the compiled tiers register the same reactions.
let fulfilled = 0, rejected = 0;
function fan(promise) {
    promise.catch(reason => { rejected += reason; });
    promise.then(value => { fulfilled += value; });
}
const batch = [];
for (let i = 0; i < 600; i++) {
    const d = deferred();
    fan(d.promise);
    batch.push(d);
}
batch.forEach((d, i) => (i % 100 === 99 ? d.reject(i) : d.resolve(i)));
await flush('hot');
console.log(fulfilled, rejected);
