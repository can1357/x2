// RUN: --jit=off --baseline=off %s
// RUN: --baseline=always %s
// RUN: --jit=on --jit-hotloop=3 %s
// STDOUT: 5000
// STDOUT: true true AggregateError [ 1 ]
// STDOUT: primes 4522315
// STDOUT: timer

function f(n) { return n === 0 ? 0 : 1 + f(n - 1); }
console.log(f(5000));
async function* numbers() { let i = 2; while (true) yield i++; }
async function* sieve(src, p) { for await (const i of src) if (i % p) yield i; }
async function primes(n) { let s = numbers(), t = 0; for (let k = 0; k < n; k++) { const p = (await s.next()).value; t += p; s = sieve(s, p); } return t; }
primes(1100).then(t => console.log('primes', t));
function* g() { try { yield 1; } finally { console.log('never'); } }
const it = g(); it.next();
async function a() { try { await new Promise(() => {}); } finally { console.log('never'); } }
a();
Promise.any([Promise.reject(1)]).catch(e => console.log(e instanceof AggregateError, e.constructor === AggregateError, e.name, e.errors));
setTimeout(() => console.log('timer'), 1);
