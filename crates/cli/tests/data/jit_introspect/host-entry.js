import * as jit from "x2:jit";
import { EventEmitter } from "node:events";

const emitter = new EventEmitter();
let lastTier, calls = 0;
function listener(n) {
    let local;
    if (n < 0) throw new Error("listener");
    if (local !== undefined || this !== emitter) throw new Error("callback frame");
    local = n;
    calls += local;
    lastTier = jit.tierHere();
}
emitter.on("tick", listener);
for (let i = 0; i < 80; i++) emitter.emit("tick", 1);
try {
    emitter.emit("tick", -1);
    throw new Error("missing exception");
} catch (e) {
    if (e.message !== "listener") throw e;
}
if (lastTier !== "baseline" || calls !== 80) throw new Error(`callback: ${lastTier} ${calls}`);

// Compiled by its loop, never anchored at its entry: a promise job calls it from Rust.
if (process.argv.includes("floor")) {
    function settled(n) {
        if (n === 0) return jit.tierHere();
        let k = 0;
        for (let j = 0; j < n; j++) k += j;
        return k;
    }
    if (settled(10000) !== 49995000 || !jit.baseline(settled) || jit.tier(settled) !== "interp") {
        throw new Error("loop baseline");
    }
    const jobTier = await Promise.resolve(0).then(settled);
    if (jobTier !== "baseline") throw new Error(`promise job: ${jobTier}`);
}

async function sum(n) {
    const keep = n + 17;
    const a = await n;
    const first = jit.tierHere();
    const b = await (a + 1);
    return [first, jit.tierHere(), keep + b];
}
jit.compileBaseline(sum);
const sums = await Promise.all([sum(20), sum(1)]);
if (JSON.stringify(sums) !== '[["baseline","baseline",58],["baseline","baseline",20]]') {
    throw new Error(`chained jobs: ${JSON.stringify(sums)}`);
}

async function* items(n) {
    const keep = n * 3;
    const sent = yield n;
    yield [jit.tierHere(), keep + sent];
}
jit.compileBaseline(items);
const stream = items(7);
if ((await stream.next()).value !== 7) throw new Error("first yield");
const { value } = await stream.next(4);
if (value[0] !== "baseline" || value[1] !== 25) throw new Error(`send: ${value}`);

const suspended = sum(3);
jit.dropBaseline(sum);
const [first, second, result] = await suspended;
if (first !== "interp" || second !== "interp" || result !== 24) throw new Error("stale continuation");
console.log("ok");
