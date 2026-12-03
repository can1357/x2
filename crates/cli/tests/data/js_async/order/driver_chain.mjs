// RUN: %s
// STDOUT: leaf:a@a leaf:b@b leaf:c@c w1:a@a plain:a@a w1:b@b plain:b@b w1:c@c plain:c@c mt:a@a w2:a@a mt:b@b uncaught:boom w2:b@b mt:c@c w2:c@c fin:a@a fin:b@b fin:c@c then:a@a then:b@b then:c@c tick:a@a tick:b@b tick:c@c
import { AsyncLocalStorage } from 'node:async_hooks';

// Resumptions of async functions interleaved with plain promise jobs, microtasks and ticks:
// one FIFO order, each job in the context captured when it was scheduled, and a job that
// throws is reported without disturbing the jobs after it.
const context = new AsyncLocalStorage();
const log = [];
const note = tag => log.push(`${tag}@${context.getStore()}`);
async function leaf(tag) {
    note(`leaf:${tag}`);
}
async function worker(tag) {
    await leaf(tag);
    note(`w1:${tag}`);
    queueMicrotask(() => {
        note(`mt:${tag}`);
        if (tag === 'b') throw new Error('boom');
    });
    process.nextTick(() => note(`tick:${tag}`));
    await null;
    note(`w2:${tag}`);
    return tag;
}
process.on('uncaughtException', error => log.push(`uncaught:${error.message}`));
for (const id of ['a', 'b', 'c']) {
    context.run(id, () => {
        const done = (async () => worker(id))();
        done.finally(() => note(`fin:${id}`)).then(value => note(`then:${value}`));
        Promise.resolve().then(() => note(`plain:${id}`));
    });
}
await new Promise(resolve => setTimeout(resolve, 0));
console.log(log.join(' '));
