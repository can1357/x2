// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --jit-hotloop=5 %s
// STDOUT: js_reference_call.out

class C {
    #field;
    constructor(v, f) { this.v = v; this.#field = f; }
    #method(x) { return this.v + x; }
    run(x) { return this.#method(x) + this.#field(x); }
}
function read(x, extra = 3) { return this.v + x + extra; }
const arrow = x => x + 1;
const fail = () => { throw Error('read call/apply instead of invoking the reference'); };
Object.defineProperties(read, {call:{get:fail},apply:{get:fail}});
Object.defineProperty(arrow, 'call', {get:fail});
const a = new C(2, read), b = new C(10, arrow);
const o = { v: 7, f: read };
let sum = 0;
for (let i = 0; i < 500; ++i) {
    sum += a.run(i) + b.run(i) + o['f'](i);
}
if (o['f'](...[2]) !== 12 || o['f']?.(1, 4, 99) !== 12) throw Error('spread / optional');
let got = null;
const proxy = new Proxy(read, { apply(_target, receiver, args) { got = receiver; return args[0]; } });
o.f = proxy;
if (o['f'](42) !== 42 || got !== o) throw Error('proxy receiver');
// (2i+7) + (2i+11) + (i+10) = 5i+28.
console.log(sum);
