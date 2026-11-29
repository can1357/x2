// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --baseline=off %s
// RUN: --jit=on --baseline=on %s
// RUN: --jit=on --baseline=on --jit-hotloop=3 %s
// STDOUT-FILE: jit_shape_numeric_sort.js.out

// Array.prototype.sort/toSorted with the comparators `a - b` and `b - a`, and reduce with
// `a + b`: the natively sorted and folded inputs next to the ones that must take the
// general path. Every round gives the lines of the first one.
const asc = (a, b) => a - b;
const desc = (a, b) => b - a;
const add = (a, b) => a + b;

function show(values) {
    let out = "";
    for (let i = 0; i < values.length; i++) {
        const x = values[i];
        const text = !(i in values) ? "hole" : Object.is(x, -0) ? "-0" : typeof x === "string" ? `'${x}'` : String(x);
        out += (i ? "," : "") + text;
    }
    return out;
}

// Order-sensitive digest of numbers in quarters, telling -0 from 0 and 1 from 1.0 by nothing
// but position: equal keys carry their original index in `tags`.
function digest(values, tags) {
    let h = 7;
    for (let i = 0; i < values.length; i++) {
        const x = values[i];
        const word = Object.is(x, -0) ? 3 : Math.round(x * 4) + 5;
        h = (h * 31 + word + (tags ? tags.get(x) ?? 0 : 0)) % 1000000007;
    }
    return h;
}

function sortedBy(values, less) {
    for (let i = 1; i < values.length; i++) {
        if (less(values[i], values[i - 1])) return false;
    }
    return true;
}

function same(xs, ys) {
    if (xs.length !== ys.length) return false;
    for (let i = 0; i < xs.length; i++) {
        if (!Object.is(xs[i], ys[i])) return false;
    }
    return true;
}

// Inputs longer than any insertion-sort threshold, one for each way the values can tie:
// ints in a narrow and in a wide range, floats with fractions, ints beside such floats,
// both zeros among ints, ints beside floats equal to them, and ints with a single -0.
const LARGE = 3000;
const inputs = { dense: [], sparse: [], floats: [], mixed: [], zeros: [], halves: [], lone: [] };
for (let i = 0; i < LARGE; i++) {
    const n = (i * 7919) % 1009;
    inputs.dense.push(n - 500);
    inputs.sparse.push(n * 1000003 - 400000000);
    inputs.floats.push(n + 0.25 + (i % 4) / 4);
    inputs.mixed.push(i % 3 ? n + 0.5 : n);
    inputs.zeros.push(i % 5 === 0 ? -0 : i % 5 === 1 ? 0 : (n % 7) - 3);
    inputs.halves.push(i % 2 ? n : (n * 2) / 2);
    inputs.lone.push(i === 1234 ? -0 : n - 500);
}
const { dense, sparse, floats, mixed } = inputs;
// What a stable sort gives, from comparators that are called for every comparison.
const up = {};
const down = {};
for (const name in inputs) {
    up[name] = inputs[name].toSorted((x, y) => (x < y ? -1 : x > y ? 1 : 0));
    down[name] = inputs[name].toSorted((x, y) => (x > y ? -1 : x < y ? 1 : 0));
}

function numericSorts() {
    const lines = [];
    lines.push(show([3, 1, 2].sort(asc)) + " " + show([3, 1, 2].sort(desc)) + " " + show([2, 1].sort(asc)) + " " + show([7].sort(desc)));
    lines.push(show([0, -0, 0, -0].sort(asc)) + " " + show([-0, 0, -0, 0].sort(asc)) + " " + show([0, -0, 0, -0].sort(desc)) + " " + show([-0, 0, -0, 0].sort(desc)));
    lines.push(show([1, -0, -1, 0, -0, 1, 0].sort(asc)) + " " + show([1, -0, -1, 0, -0, 1, 0].sort(desc)));
    lines.push(show([3, 0, 1, -0, 0, 2].sort(asc)) + " " + show([3, 0, 1, -0, 0, 2].sort(desc)) + " " + show([-0, 5, -3].sort(asc)));
    // A float equal to one of the ints: sorted, and the same four numbers.
    const two = 0.5 + 1.5;
    const pair = [2, 1, two, 1.5].sort(asc);
    lines.push(`${show(pair)} ${pair.length} ${pair[0] + pair[1] + pair[2] + pair[3]} ${show([2, 1, two, 1.5].sort(desc))} ${show([8 / 4, 2, 6 / 3].sort(asc))}`);
    const edges = [1.5, -0, 0, 1, -Infinity, Infinity, 2 ** 53, -(2 ** 53), 0.1, 1e300, -1e-300, Infinity, -Infinity, 5e-324];
    lines.push(show([...edges].sort(asc)));
    lines.push(show([...edges].sort(desc)));
    lines.push(show([Infinity, 1, -Infinity, Infinity, 2, -Infinity].sort(asc)) + " " + show([1, Infinity, -Infinity, 0].sort(desc)));
    const boundary = [2 ** 46, 2 ** 46 - 1, -(2 ** 46), -(2 ** 46) - 1, 2 ** 47, 5, 2 ** 46 - 0.5, 2 ** 46 + 1, 2 ** 46 - 2];
    lines.push(show([...boundary].sort(asc)));
    lines.push(show([...boundary].sort(desc)));
    lines.push(show([2.5, 1, 3.25, 2, 1.75, 3].sort(asc)) + " " + show([2.5, 1, 3.25, 2, 1.75, 3].sort(desc)));

    for (const name in inputs) {
        const input = inputs[name];
        const a = [...input].sort(asc);
        const d = [...input].sort(desc);
        lines.push(`${name} ${same(a, up[name])} ${same(d, down[name])} ${same(input.toSorted(asc), a)} ${same(input.toSorted(desc), d)} ${digest(a)} ${digest(d)} ${a[0]} ${a[1500]} ${d[0]} ${d[1500]} ${a.length}`);
    }
    const lone = [...inputs.lone].sort(asc);
    let zerosAt = "";
    for (let i = 0; i < LARGE; i++) {
        if (lone[i] === 0) zerosAt += Object.is(lone[i], -0) ? "-" : "+";
    }
    lines.push(`${zerosAt} ${inputs.dense[0]} ${inputs.dense[1]} ${Object.is(inputs.lone[1234], -0)}`);

    const receiver = [3, 1, 2];
    const frozenLength = [3, 1, 2];
    Object.defineProperty(frozenLength, "length", { writable: false });
    lines.push(`${receiver.sort(asc) === receiver} ${show(receiver)} ${receiver.toSorted(desc) !== receiver} ${show(receiver)} ${show(frozenLength.sort(asc))}`);
    return lines;
}

class Samples extends Array {
    total() {
        return this.reduce(add, 0);
    }
}

function generalSorts() {
    const lines = [];
    lines.push(show([5, NaN, 4, 3].sort(asc)) + " " + show([NaN, 2, 1].sort(asc)) + " " + show([2, 1, NaN, 0].sort(asc)) + " " + show([NaN].sort(asc)) + " " + show([NaN, NaN].sort(desc)));
    const holey = [3, undefined, 1, , 2, undefined, , 0];
    const sortedHoley = holey.sort(asc);
    lines.push(`${show(sortedHoley)} ${sortedHoley.length} ${5 in sortedHoley} ${6 in sortedHoley} ${show([3, , 1, undefined].toSorted(desc))} ${show([undefined, undefined].sort(asc))} ${show([, ,].sort(asc))}`);
    lines.push(show([3, "10", 1, "2"].sort(asc)) + " " + show([3, null, 1, true, false].sort(desc)) + " " + show(["b", "a"].sort(asc)));
    const boxed = [{ valueOf: () => 2 }, 3, 1].sort(asc);
    lines.push(`${typeof boxed[0]} ${typeof boxed[1]} ${boxed[2]}`);
    try {
        [3n, 1n, 2n].sort(asc);
        lines.push("no throw");
    } catch (error) {
        lines.push(error.constructor.name);
    }

    const samples = Samples.from([3, -0, 1.5, 0, 2]);
    const sortedSamples = samples.sort(asc);
    const copied = samples.toSorted(desc);
    lines.push(`${sortedSamples === samples} ${samples instanceof Samples} ${show(samples)} ${copied instanceof Samples} ${Array.isArray(copied)} ${show(copied)} ${samples.total()}`);
    const counts = Samples.from([3, 1, 2]);
    const sortedCounts = counts.sort(desc);
    lines.push(`${sortedCounts === counts} ${counts instanceof Samples} ${counts.length} ${show(counts)} ${counts.sort(asc) === counts} ${show(counts)} ${counts.total()}`);

    const frozen = Object.freeze([3, 1, 2]);
    let frozenResult = "no throw";
    try {
        frozen.sort(asc);
    } catch (error) {
        frozenResult = error.constructor.name;
    }
    const readOnly = [3, 1, 2];
    Object.defineProperty(readOnly, 1, { writable: false });
    let readOnlyResult = "no throw";
    try {
        readOnly.sort(asc);
    } catch (error) {
        readOnlyResult = error.constructor.name;
    }
    const watched = [3, 1, 2];
    let stores = 0;
    Object.defineProperty(watched, 0, { get: () => 5, set: () => { stores++; } });
    watched.sort(asc);
    lines.push(`${frozenResult} ${show(frozen)} ${readOnlyResult} ${show(readOnly)} ${show(watched)} ${stores} ${show(Object.freeze([1, 2, 3]).toSorted(desc))}`);

    const like = Array.prototype.sort.call({ 0: 3, 1: 1, 2: 2, length: 3 }, asc);
    const viaArguments = (function () {
        Array.prototype.sort.call(arguments, desc);
        return show(Array.from(arguments));
    })(1, 3, 2);
    lines.push(`${like[0]}${like[1]}${like[2]} ${viaArguments} ${show(Array.from(new Proxy([3, 1, 2], {}).sort(asc)))}`);

    // Stability, through comparators that are not `a - b` over the parameters themselves.
    const rows = [];
    for (let i = 0; i < 400; i++) rows.push({ key: (i * 37) % 11, seq: i });
    const byKey = [...rows].sort((x, y) => x.key - y.key);
    const byKeyDown = rows.toSorted((x, y) => y.key - x.key);
    let stable = true;
    for (let i = 1; i < byKey.length; i++) {
        if (byKey[i - 1].key === byKey[i].key && byKey[i - 1].seq > byKey[i].seq) stable = false;
        if (byKeyDown[i - 1].key === byKeyDown[i].key && byKeyDown[i - 1].seq > byKeyDown[i].seq) stable = false;
    }
    const truncated = [1.9, 2.1, 1.2, 2.8, 1.5, 0.3, 2.2].sort((x, y) => Math.trunc(x) - Math.trunc(y));
    const tags = new Map();
    const tagged = [];
    for (let i = 0; i < 600; i++) {
        const x = ((i * 53) % 29) + (i % 16) / 16;
        tagged.push(x);
        tags.set(x, i % 7);
    }
    const floors = tagged.toSorted((x, y) => {
        return (x | 0) - (y | 0);
    });
    lines.push(`${stable} ${byKey[0].seq} ${byKey[399].seq} ${byKeyDown[0].seq} ${show(truncated)} ${digest(floors, tags)} ${floors[0]} ${floors[599]}`);
    return lines;
}

function reductions() {
    const lines = [];
    lines.push(`${[1, 2, 3].reduce(add)} ${[1, 2, 3].reduce(add, 10)} ${[1, 2, 3].reduceRight(add, 10)} ${[1, 2, 3].reduce((a, b) => b + a, 0)} ${[1, 2, 3].reduce((a, b) => a + a, 1)} ${[1, 2, 3].reduce((a, b) => b + b, 1)} ${[5].reduce(add)} ${[].reduce(add, 7)}`);
    // The string stops the native loop: the calls resume at its index with the sum so far.
    lines.push(`${[1, 2, "3", 4, 5].reduce(add, 0)} ${[1, 2, "3", 4, 5].reduceRight(add, 0)} ${[1, 2, "3", 4, 5].reduce(add)} ${[1, 2, 3].reduce(add, "s")} ${[1, 2, 3].reduce(add, undefined)} ${[1, 2, 3].reduce(add, null)} ${[1, 2, 3].reduce(add, true)}`);
    lines.push(`${[1, 2, , 4].reduce(add, 0)} ${[1, 2, , 4].reduceRight(add)} ${[, 5, ,].reduceRight(add)} ${[, ,].reduce(add, 7)} ${[1, undefined, 2].reduce(add, 0)}`);
    lines.push(`${[1.5, 2, -0].reduce(add)} ${Object.is([-0, -0].reduce(add), -0)} ${Object.is([-0].reduce(add, 0), 0)} ${Object.is([0].reduce(add, -0), 0)} ${[0.1, 0.2, 0.3].reduce(add, 0)} ${[0.1, 0.2, 0.3].reduceRight(add, 0)}`);
    lines.push(`${[2 ** 46 - 1, 1, 1, -5].reduce(add)} ${[2 ** 46 - 1, 1, 1, -5].reduce(add, 0)} ${[-(2 ** 46), -1, 7].reduce(add, 0)} ${[2 ** 52, 2 ** 52, 1, 1].reduce(add, 0)} ${[2 ** 46 - 1, 2 ** 46 - 1, 3].reduceRight(add, 2)} ${[1, 2, 3].reduce(add, 0.5)}`);
    lines.push(`${[1, 2, 3].reduce((a, b) => a - b, 0)} ${[1, 2, 3].reduceRight((a, b) => a - b)} ${Object.is([5, 3].reduce((a, b) => a * b, -0), -0)} ${[1, 2, 3].reduce((a, b) => a === b, 1)} ${[6, 3, 5].reduce((a, b) => a & b)} ${[1, 2, 3].reduce((a, b) => a < b)}`);

    let conversions = 0;
    const grown = [1, 2, 3];
    const withObject = [1, 2, { valueOf() { conversions++; grown.push(100); return 10; } }, 4];
    lines.push(`${withObject.reduce(add, 0)} ${withObject.reduceRight(add, 0)} ${conversions} ${grown.length}`);
    const shrinking = [1, 2, 3, 4];
    const shrunk = shrinking.reduce((a, b, i, array) => {
        if (i === 1) array.length = 2;
        return a + b;
    }, 0);
    lines.push(`${shrunk} ${shrinking.length} ${dense.reduce(add)} ${dense.reduceRight(add, 0)} ${sparse.reduce(add, 0)} ${floats.reduce(add, 0)} ${mixed.reduceRight(add)} ${new Samples(4, 5, 6).total()}`);
    for (const empty of [() => [].reduce(add), () => [, ,].reduce(add), () => [].reduceRight(add), () => [, , ,].reduceRight(add)]) {
        try {
            empty();
            lines.push("no throw");
        } catch (error) {
            lines.push(`${error.constructor.name}: ${error.message}`);
        }
    }
    return lines;
}

function round() {
    return [...numericSorts(), ...generalSorts(), ...reductions()].join("\n");
}

const first = round();
let different = 0;
for (let k = 0; k < 40; k++) {
    if (round() !== first) different++;
}
console.log(first);
console.log(`rounds that differ: ${different}`);
