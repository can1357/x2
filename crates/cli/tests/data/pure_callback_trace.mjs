// RUN: %tiers %s
// STDOUT: traced from [4,4,4] 3 [0,1,2] 3 map [4,4,4] 3 [0,1,2] 3
// STDOUT: traced filter [7,8,9] 3 forEach undefined 3 some true 2 every true 3
// STDOUT: traced find 8 2 findLastIndex 2 1
// STDOUT: traced typed some true 2 map [4,4,4] 3 flatMap [4,4,4] 3 Map.forEach 2 replace a4b4 2
// STDOUT: traced from [4,4,4] 3 [0,1,2] 3 map [4,4,4] 3 [0,1,2] 3
// STDOUT: traced filter [7,8,9] 3 forEach undefined 3 some true 2 every true 3
// STDOUT: traced find 8 2 findLastIndex 2 1
// STDOUT: traced typed some true 2 map [4,4,4] 3 flatMap [4,4,4] 3 Map.forEach 2 replace a4b4 2
// STDOUT: bool key [null,"one",null] [null,"one",null]

// Builtins use the results of `() => 4` and `(_, i) => i` without calling them, except while
// a tracing function must see each call: on the first run, whose callbacks may not be
// compiled yet, and on the second. A Python dict's `True` key is the index 1 of an
// array-like.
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
    const [filtered, filterCalls] = traced_calls(() => [7, 8, 9].filter(four), "four");
    const [each, eachCalls] = traced_calls(() => [7, 8, 9].forEach(four), "four");
    const [some, someCalls] = traced_calls(() => [7, 8, 9].some(index), "index");
    const [every, everyCalls] = traced_calls(() => [7, 8, 9].every(four), "four");
    console.log("traced filter", JSON.stringify(filtered), filterCalls, "forEach", String(each), eachCalls,
        "some", some, someCalls, "every", every, everyCalls);
    const [found, findCalls] = traced_calls(() => [7, 8, 9].find(index), "index");
    const [last, lastCalls] = traced_calls(() => [7, 8, 9].findLastIndex(four), "four");
    console.log("traced find", found, findCalls, "findLastIndex", last, lastCalls);
    const [typedSome, typedSomeCalls] = traced_calls(() => new Int8Array(3).some(index), "index");
    const [typedMap, typedMapCalls] = traced_calls(() => Array.from(new Int8Array(3).map(four)), "four");
    const [flat, flatCalls] = traced_calls(() => [7, 8, 9].flatMap(four), "four");
    const [, mapCalls] = traced_calls(() => new Map([[1, 2], [3, 4]]).forEach(four), "four");
    const [replaced, replaceCalls] = traced_calls(() => "aXbX".replace(/X/g, four), "four");
    console.log("traced typed some", typedSome, typedSomeCalls, "map", JSON.stringify(typedMap), typedMapCalls,
        "flatMap", JSON.stringify(flat), flatCalls, "Map.forEach", mapCalls, "replace", replaced, replaceCalls);
}
run();
run();
console.log("bool key", JSON.stringify(Array.from(bool_keyed)), JSON.stringify(Array.from(bool_keyed, (v) => v)));
