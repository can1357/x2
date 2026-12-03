// RUN: %tiers %s
// RUN: --jit=on --jit-hotloop=3 --gc-verify %s
// RUN: --jit=off --baseline=off --gc-stress %s
// STDOUT-FILE: job_return.out
import { AsyncLocalStorage } from 'node:async_hooks';

// What an async function resumed by a job returns settles its promise in the same job:
// primitives at once, thenables and promises through their own jobs, a throw as a
// rejection; whatever waits on the promise (nothing, one await, an await and a `then`, only
// handlers) runs in FIFO order with the jobs around it, each in its subscriber's context.
const context = new AsyncLocalStorage();
let log = [];
const note = tag => log.push(`${tag}@${context.getStore()}`);
const show = value =>
    typeof value === 'bigint' ? `${value}n` : typeof value === 'object' && value ? JSON.stringify(value) : String(value);
const kinds = ['num', 'str', 'undef', 'big', 'obj', 'thenable', 'promise', 'throw'];
async function leaf(kind, gate) {
    await gate;
    note(`leaf:${kind}`);
    switch (kind) {
        case 'num': return 1;
        case 'str': return `text-${kind}`;
        case 'undef': return;
        case 'big': return 10n ** 30n;
        case 'obj': return { kind };
        case 'thenable': return { then(ok) { note('then-read'); ok(kind); } };
        case 'promise': return Promise.resolve(kind);
        default: throw new Error(kind);
    }
}
async function one(kind, gate) {
    try {
        const value = await leaf(kind, gate);
        note(`one:${show(value)}`);
        return value;
    } catch (error) {
        note(`one-caught:${error.message}`);
    }
}
async function outer(kind, gate) {
    note(`outer:${show(await one(kind, gate))}`);
}
const consumers = {
    none: (kind, gate) => { leaf(kind, gate).catch(() => {}); },
    dropped: (kind, gate) => { if (kind !== 'throw') leaf(kind, gate); },
    chain: (kind, gate) => { outer(kind, gate); },
    spilled: (kind, gate) => {
        const done = leaf(kind, gate);
        done.then(value => note(`then:${show(value)}`), error => note(`then-caught:${error.message}`));
        (async () => {
            try { note(`await:${show(await done)}`); } catch (error) { note(`await-caught:${error.message}`); }
        })();
        done.finally(() => note('finally')).catch(() => {});
    },
    handlers: (kind, gate) => {
        leaf(kind, gate).then(value => note(`only:${show(value)}`)).catch(error => note(`caught:${error.message}`));
    },
    twice: (kind, gate) => {
        const done = leaf(kind, gate);
        const wait = async tag => {
            try { note(`${tag}:${show(await done)}`); } catch (error) { note(`${tag}-caught:${error.message}`); }
        };
        wait('first');
        wait('second');
    },
};
async function round() {
    log = [];
    for (const [name, consume] of Object.entries(consumers)) {
        let release;
        const gate = new Promise(resolve => { release = resolve; });
        for (const kind of kinds) {
            context.run(`${name}.${kind}`, () => consume(kind, gate));
        }
        context.run(`${name}.mt`, () => queueMicrotask(() => note('microtask')));
        release();
        context.run(`${name}.late`, () => queueMicrotask(() => note('late')));
    }
    await new Promise(resolve => setTimeout(resolve, 0));
    return log.join(' ');
}
const first = await round();
let same = true;
for (let i = 0; i < 40; i++) {
    same &&= (await round()) === first;
}
console.log(first);
console.log(same);
