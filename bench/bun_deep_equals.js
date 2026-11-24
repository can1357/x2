import { deepEquals } from "bun";

const iterations = Number(process.argv[2] ?? 30000);

function measure(label, a, equal, different) {
    const candidates = [equal, different];
    let hits = 0;
    for (let i = 0; i < 100; i++) {
        if (deepEquals(a, candidates[i & 1]) !== ((i & 1) === 0)) throw new Error(label);
    }
    const start = performance.now();
    for (let i = 0; i < iterations; i++) if (deepEquals(a, candidates[i & 1])) hits++;
    const elapsed = performance.now() - start;
    if (hits !== Math.ceil(iterations / 2)) throw new Error(label);
    console.log(label, (elapsed * 1000 / iterations).toFixed(3), "µs/call");
}

function record() { return { id: 42, name: "item", ready: true }; }
function sequence() { const a = []; for (let i = 0; i < 64; i++) a.push(i); return a; }
function nested() { return { items: [record(), record(), record(), record()], meta: { valid: true, version: 2 } }; }

const otherRecord = record(), otherArray = sequence(), otherNested = nested(), otherBytes = new Uint8Array(1024);
otherRecord.ready = false;
otherArray[63]++;
otherNested.meta.version++;
otherBytes[1023]++;
measure("record", record(), record(), otherRecord);
measure("array64", sequence(), sequence(), otherArray);
measure("nested", nested(), nested(), otherNested);
measure("uint8_1k", new Uint8Array(1024), new Uint8Array(1024), otherBytes);
