// RUN: --jit=off --baseline=off %s
// RUN: --baseline=always %s
// RUN: --jit=on --jit-hotloop=2 %s

import {observe, caller, has_dead, fail, python_control} from "py:live_probe";
function escaped() {
    const dead = {v:5};
    if (dead.v !== 5) throw "setup";
    return caller();
}
function ordinary(i) {
    const dead = {v:i};
    if (dead.v !== i) throw "setup";
    const cell = {v:i};
    const read = () => cell.v;
    let saved = {v:i+1};
    let present;
    try {
        present = observe();
        saved = fail();
    } catch {
        if (saved.v !== i + 1) throw "lost exceptional edge";
    } finally {
        if (read() !== i || saved.v !== i + 1) throw "lost cell or finally edge";
    }
    return present;
}
function debugScope() {
    debugger;
    const dead = {v:1};
    return dead.v === 1 ? observe() : -1;
}
function evalScope() {
    const dead = {v:2};
    if (eval("dead.v") !== 2) throw "eval";
    return observe();
}
function argumentsScope(a) {
    const dead = {v:a};
    return arguments[0] === dead.v ? observe() : -1;
}
function* generatorScope() {
    const dead = {v:3};
    yield dead.v;
    yield observe();
}
let asyncSeen = -1;
async function asyncScope() {
    const dead = {v:4};
    if (dead.v === 4) asyncSeen = observe();
}
asyncScope();
let sum = 0;
for (let i = 0; i < 18; i++) sum += ordinary(i);
const g = generatorScope();
// STDOUT: 0 0 1 1 1 3 1 1 1
console.log(sum, has_dead(escaped()), debugScope(), evalScope(), argumentsScope(3), g.next().value, g.next().value, asyncSeen, python_control());
