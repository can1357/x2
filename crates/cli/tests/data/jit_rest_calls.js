// Calls with rest parameters, spread arguments, `apply`, `Reflect.apply` and `arguments` whose
// arrays escape, are mutated or captured, and whose callees leave their traces in the middle
// (a type change, an exception): every tier prints what node prints.
const N = 600;
const out = [];
const log = (...parts) => out.push(parts.join(" "));

// The rest array escapes: returned, stored, compared by identity.
{
    const f = (...xs) => xs;
    const kept = [];
    let distinct = 0;
    let previous = null;
    for (let i = 0; i < N; i++) {
        const xs = f(i, i + 1);
        if (xs !== previous) distinct++;
        previous = xs;
        if (i % 100 === 0) kept.push(xs);
    }
    log("escape", distinct, JSON.stringify(kept), Array.isArray(previous));
}

// The rest array is mutated in the callee.
{
    const f = (a, ...xs) => {
        xs.push(a);
        xs[0] = xs[0] * 2;
        const last = xs.pop();
        xs.unshift(last);
        return xs.join(",");
    };
    let text = "";
    for (let i = 0; i < N; i++) {
        const r = f(i, i + 1, i + 2);
        if (i % 150 === 0) text += r + ";";
    }
    log("mutate", text);
}

// Closures capture the rest array; later calls see their own arrays.
{
    const make = (...xs) => () => { xs.push(xs.length); return xs.length; };
    const closures = [];
    let s = 0;
    for (let i = 0; i < N; i++) {
        const c = make(i, i);
        s += c();
        if (i % 200 === 0) closures.push(c);
    }
    log("capture", s, closures.map((c) => c() + c()).join(","));
}

// Missing and extra arguments around a rest parameter, and defaults.
{
    const f = (a, b = 10, ...rest) => `${a}|${b}|${rest.length}|${rest[rest.length - 1]}`;
    const results = new Set();
    for (let i = 0; i < N; i++) {
        results.add(f());
        results.add(f(i % 3));
        results.add(f(1, undefined, i % 2, "x"));
    }
    log("shapes", [...results].join(" "));
}

// A type change in the middle of the loop leaves the callee's trace inside it.
{
    const f = (...xs) => {
        let s = 0;
        for (const x of xs) s += typeof x === "number" ? x : x.length;
        return s + xs.length;
    };
    let s = 0;
    for (let i = 0; i < N; i++) s += f(i, i < N / 2 ? 1 : "abc", i);
    log("deopt", s);
}

// Throwing from a callee with a rest parameter, caught by the caller.
{
    const f = (...xs) => {
        if (xs[0] % 97 === 0) throw new RangeError("bad " + xs.length);
        return xs[0];
    };
    let s = 0;
    let caught = 0;
    for (let i = 0; i < N; i++) {
        try {
            s += f(i, i);
        } catch (error) {
            caught++;
            s -= error.message.length;
        }
    }
    log("throw", s, caught);
}

// `this` and rest in methods, called plainly, as methods, through `call` and `apply`.
{
    const o = {
        k: 3,
        m(...xs) { return (this === undefined ? "u" : this.k) + ":" + xs.length; },
    };
    const m = o.m;
    const seen = new Set();
    for (let i = 0; i < N; i++) {
        seen.add(o.m(i));
        seen.add(m.call({ k: i % 2 }, 1, 2));
        seen.add(m.apply(o, [1, 2, 3]));
        seen.add(Reflect.apply(m, { k: "r" }, []));
    }
    log("this", [...seen].sort().join(" "));
}

// Spread forwarding of a rest array, mutated before and after.
{
    const g = (...ys) => ys.length + ":" + ys.join("");
    const f = (...xs) => {
        const before = g(...xs);
        xs.push("z");
        return before + "/" + g(...xs, ...xs);
    };
    let last = "";
    for (let i = 0; i < N; i++) last = f(i % 10, "y");
    log("forward", last);
}

// `apply` over arrays that change shape: holes, own properties, other lengths, an
// `arguments` object, array-likes; and a target that changes.
{
    const g = function (a, b, c) { return `${a}-${b}-${c}`; };
    const h = function (...xs) { return xs.length; };
    const holes = [1, , 3];
    const props = [1, 2, 3];
    props.extra = true;
    const seen = new Set();
    for (let i = 0; i < N; i++) {
        const target = i < N / 2 ? g : h;
        seen.add(String(target.apply(null, [i % 2, 2, 3])));
        seen.add(String(target.apply(null, holes)));
        seen.add(String(target.apply(null, props)));
        seen.add(String(target.apply(null, i % 3 === 0 ? [1] : [1, 2, 3, 4])));
        seen.add(String(target.apply(null, { length: 2, 0: "a", 1: "b" })));
        seen.add(String((function () { return target.apply(null, arguments); })(7, 8, 9)));
    }
    log("apply", [...seen].join(" "));
}

// Sloppy `arguments`: its length and items, beside a rest parameter.
{
    function f(a) {
        arguments[1] = "w";
        return arguments.length + ":" + arguments[0] + ":" + arguments[1] + ":" + a;
    }
    function g(a, ...rest) { return arguments.length + rest.length; }
    const seen = new Set();
    let s = 0;
    for (let i = 0; i < N; i++) {
        seen.add(f(i % 2));
        seen.add(f(1, 2, 3));
        s += g(i, i, i);
    }
    log("arguments", [...seen].join(" "), s);
}

// `Math.max(...xs)` and `push(...xs)` with rest arrays.
{
    const max = (...xs) => Math.max(...xs);
    const into = [];
    let s = 0;
    for (let i = 0; i < N; i++) {
        s += max(i, 3, i % 7);
        into.push(...[i, i]);
    }
    log("natives", s, into.length, into[into.length - 1]);
}

for (const line of out) console.log(line);
