// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 %s
// RUN: --jit=on --baseline=on --jit-hotloop=3 %s
// STDOUT: calls 0 2430 1215 1230

// A trace answers `forEach`, `map` and `some` of a callback with a pure body without calling
// it. The first call of `rounds` records its loop; a tracing function set before a later call
// sees every call (30 rounds of 40 + 40 + 1: `some` stops at the first element), as one set
// inside the loop does from that round on (15 rounds).
import { start_counting, stop_counting } from "./pure_callback_trace.py";

function four() { return 4; }
const rows = Array.from({ length: 40 }, (_, i) => i % 3);

function rounds(count, startAt) {
    let total = 0;
    for (let round = 0; round < count; round++) {
        if (round === startAt) start_counting("four");
        rows.forEach(four);
        total += rows.map(four).length + (rows.some(four) ? 1 : 0);
    }
    return total;
}

rounds(30, -1);
const untraced = stop_counting();
start_counting("four");
rounds(30, -1);
const traced = stop_counting();
const total = rounds(30, 15);
console.log("calls", untraced, traced, stop_counting(), total);
