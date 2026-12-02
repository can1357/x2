// RUN: %tiers %s
// STDOUT: traced [4,4,4] 3 [0,1,2] 3
// STDOUT: traced [4,4,4] 3 [0,1,2] 3
// STDOUT: bool key [null,"one",null] [null,"one",null]

// `Array.from` fills the results of `() => 4` and `(_, i) => i` without calling them, except
// while a tracing function must see each call: on the first run, whose callbacks may not be
// compiled yet, and on the second. A Python dict's `True` key is the index 1.
import { traced_calls, bool_keyed } from "./array_from_fill_trace.py";

function run() {
    function four() { return 4; }
    function index(_, i) { return i; }
    const [literal, literalCalls] = traced_calls(() => Array.from({ length: 3 }, four), "four");
    const [indexes, indexCalls] = traced_calls(() => Array.from({ length: 3 }, index), "index");
    console.log("traced", JSON.stringify(literal), literalCalls, JSON.stringify(indexes), indexCalls);
}
run();
run();
console.log("bool key", JSON.stringify(Array.from(bool_keyed)), JSON.stringify(Array.from(bool_keyed, (v) => v)));
