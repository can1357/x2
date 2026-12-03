// RUN: %tiers %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 --deopt-stress %s
// STDOUT-FILE: jit_call_tail_side_trace.out
// A drain loop whose trace ended before its call (the inner loop two frames down could not
// be followed then) keeps handing that call to the interpreter, since the loop is entered
// through its continuation and never retired. Once the callee has an entry trace the hot
// tail grows a side trace at the call. Afterwards the callee's paths change: a longer inner
// loop, a throw, a pending promise; the order of the continuations stays node's.
"use strict";
class Hub {
    #queue = [];
    #draining = false;
    #seen = 0;
    constructor(parts) { this.parts = parts; this.log = []; }
    #reserve(item) {
        let total = 0;
        for (const part of this.parts) total += part * item.n;
        return total;
    }
    async #emit(item) {
        const weight = this.#reserve(item);
        if (item.fail) throw new RangeError(`bad ${item.n}`);
        await item.wait;
        this.#seen += weight;
    }
    async #drain() {
        try {
            while (this.#queue.length > 0) {
                const batch = this.#queue;
                this.#queue = [];
                for (const item of batch) {
                    try { await this.#emit(item); } catch (error) { this.log.push(error.message); }
                }
            }
        } finally {
            this.#draining = false;
        }
    }
    push(item) {
        this.#queue.push(item);
        if (this.#draining) return;
        this.#draining = true;
        queueMicrotask(() => void this.#drain());
    }
    get seen() { return this.#seen; }
}
async function main() {
    const hub = new Hub([2]);
    for (let round = 0; round < 8; round++) {
        if (round === 5) hub.parts = [1, 2, 3];
        for (let i = 0; i < 3000; i++) {
            hub.push({ n: i, wait: i % 1000 === 999 ? Promise.resolve(i) : undefined, fail: round === 6 && i % 1000 === 500 });
            if (i % 7 === 0) await undefined;
        }
        for (let i = 0; i < 20; i++) await undefined;
        console.log(round, hub.seen, hub.log.length);
    }
}
main();
