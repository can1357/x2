// RUN: %tiers %s
"use strict";
// STDOUT: ok
// Calls of functions with a rest parameter bind it as the general binder does: the receiver
// (method calls, `call`, `apply`, `this`-less plain calls), the leading parameters (missing
// ones `undefined`, defaults from the body) and a fresh array of the arguments past them,
// whose elements survive the collection its allocation may trigger.
function assert(condition, label) {
    if (!condition) throw new Error("assertion failed: " + label);
}

function onlyRest(...rest) { return rest; }
function lead(a, b = "dflt", ...rest) { return [a, b, rest]; }
function withThis(a, ...rest) { return [this, a, rest]; }
const arrow = (x, ...rest) => [x, rest];
const obj = { name: "obj", withThis, lead };
class Box {
    constructor(...items) { this.items = items; }
    method(first, ...more) { return [this, first, more]; }
}

const same = (a, b) => JSON.stringify(a) === JSON.stringify(b);
for (let i = 0; i < 200; i++) {
    const r0 = onlyRest();
    assert(Array.isArray(r0) && r0.length === 0, "empty rest");
    const r1 = onlyRest(i, "s", null);
    assert(same(r1, [i, "s", null]) && r1 !== onlyRest(i, "s", null), "fresh rest array " + i);
    assert(same(lead(), [undefined, "dflt", []]), "missing leading parameters");
    assert(same(lead(1), [1, "dflt", []]), "one leading argument");
    assert(same(lead(1, 2, 3, 4), [1, 2, [3, 4]]), "arguments past the parameters");
    assert(same(lead(1, undefined, 3), [1, "dflt", [3]]), "undefined takes the default");
    const [self, a, rest] = withThis(i, i + 1);
    assert(self === undefined && a === i && same(rest, [i + 1]), "plain call: undefined this");
    const m = obj.withThis(7, 8, 9);
    assert(m[0] === obj && m[1] === 7 && same(m[2], [8, 9]), "method call: the receiver");
    const c = withThis.call("r", 1);
    assert(c[0] === "r" && c[1] === 1 && same(c[2], []), "call: the given receiver");
    const ap = withThis.apply(obj, [1, 2, 3]);
    assert(ap[0] === obj && same(ap[2], [2, 3]), "apply: receiver and spread");
    assert(same(obj.lead(5, 6, 7), [5, 6, [7]]), "a this-less function called as a method");
    assert(same(arrow(1, 2, 3), [1, [2, 3]]), "arrow rest");
    const spread = Array.from({ length: i % 9 }, (_, k) => ({ k }));
    const back = onlyRest(...spread);
    assert(back.length === spread.length && back.every((v, k) => v === spread[k]), "spread into rest");
    const box = new Box(1, 2, i);
    assert(same(box.items, [1, 2, i]), "constructor rest");
    const bm = box.method("f", "g");
    assert(bm[0] === box && bm[1] === "f" && same(bm[2], ["g"]), "class method rest");
}
// Many objects per call: the rest array's allocation may collect while the arguments wait.
let kept = 0;
for (let i = 0; i < 2000; i++) {
    const r = onlyRest({ i }, [i], "x" + i, { j: i + 1 });
    kept += (r[0].i - i) + (r[1][0] - i) + (r[3].j - i - 1) + (r[2] === "x" + i ? 0 : 1);
    if (i % 500 === 0) Bun.gc(true);
}
assert(kept === 0, "rest elements survive collection " + kept);
console.log("ok");
