// Hot loops of calls with rest parameters, spread arguments, `apply`, `Reflect.apply` and
// `arguments`, each in a function of its own whose loop trace `jit_rest_calls.rs` inspects:
// the callee inlined, the rest array and spread lists never made when they do not escape.
const N = 3000;
const g3 = (a, b, c) => a + b + c;
const g2 = (a, b) => a + b;
const three = [1, 2, 3];

function restLength() {
    const f = (...xs) => xs.length;
    let s = 0;
    for (let i = 0; i < N; i++) s += f(i, i);
    return s;
}

function restLeading() {
    const f = (a, ...xs) => a + xs.length;
    let s = 0;
    for (let i = 0; i < N; i++) s += f(i, i, i);
    return s;
}

function restItems() {
    const f = (...xs) => xs[0] + xs[1];
    let s = 0;
    for (let i = 0; i < N; i++) s += f(i, 2);
    return s;
}

function restForwarded() {
    const f = (...xs) => g2(...xs);
    let s = 0;
    for (let i = 0; i < N; i++) s += f(i, 1);
    return s;
}

function spreadLiteral() {
    let s = 0;
    for (let i = 0; i < N; i++) s += g3(...[i, 1, 2]);
    return s;
}

function spreadArray() {
    let s = 0;
    for (let i = 0; i < N; i++) s += g3(...three);
    return s;
}

function applyLiteral() {
    const g = function (a, b, c) { return a + b + c; };
    let s = 0;
    for (let i = 0; i < N; i++) s += g.apply(null, [i, 1, 2]);
    return s;
}

function applyArray() {
    const g = function (a, b, c) { return a + b + c; };
    let s = 0;
    for (let i = 0; i < N; i++) s += g.apply(null, three);
    return s;
}

function reflectApply() {
    const g = function (a, b, c) { return a + b + c; };
    let s = 0;
    for (let i = 0; i < N; i++) s += Reflect.apply(g, null, [i, 1, 2]);
    return s;
}

function methodSpread() {
    const o = { k: 1, m(a, b) { return this.k + a + b; } };
    let s = 0;
    for (let i = 0; i < N; i++) {
        const xs = [i, 2];
        s += o.m(...xs);
    }
    return s;
}

function argumentsLength() {
    const f = function () { return arguments.length + arguments[0]; };
    let s = 0;
    for (let i = 0; i < N; i++) s += f(i, i);
    return s;
}

console.log(
    restLength(), restLeading(), restItems(), restForwarded(), spreadLiteral(), spreadArray(),
    applyLiteral(), applyArray(), reflectApply(), methodSpread(), argumentsLength(),
);
