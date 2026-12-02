// RUN: %tiers %s
// STDOUT: traced from [4,4,4] 3 [0,1,2] 3 map [4,4,4] 3 [0,1,2] 3
// STDOUT: traced from [4,4,4] 3 [0,1,2] 3 map [4,4,4] 3 [0,1,2] 3
// STDOUT: bool key [null,"one",null] [null,"one",null]

// `Array.from` and `map` fill the results of `() => 4` and `(_, i) => i` without calling
// them, except while a tracing function must see each call: on the first run, whose
// callbacks may not be compiled yet, and on the second. A Python dict's `True` key is the
// index 1 of an array-like.
import { traced_calls, bool_keyed } from "./pure_callback_trace.py";

function run() {
    function four() { return 4; }
    function index(_, i) { return i; }
    const results = [];
    for (const [name, call] of [["four", four], ["index", index]]) {
        results.push(traced_calls(() => Array.from({ length: 3 }, call), name));
    }
    for (const [name, call] of [["four", four], ["index", index]]) {
        results.push(traced_calls(() => [7, 8, 9].map(call), name));
    }
    const shown = results.map(([items, calls]) => `${JSON.stringify(items)} ${calls}`);
    console.log("traced from", shown[0], shown[1], "map", shown[2], shown[3]);
}
run();
run();
console.log("bool key", JSON.stringify(Array.from(bool_keyed)), JSON.stringify(Array.from(bool_keyed, (v) => v)));
