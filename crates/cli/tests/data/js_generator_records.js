// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --baseline=off %s
// RUN: --jit=on --baseline=on %s
// RUN: --jit=on --baseline=on --jit-hotloop=3 %s
// STDOUT-FILE: js_generator_records.js.out

const log = [];
function* g(n) { try { for (let i = 0; i < n; i++) yield i; return 'r'; } finally { log.push('fin' + n); } }
function* h() { yield 1; yield 2; return 3; }
console.log([...h()], Array.from(h()), Array.from(h(), x => x * 2));
const [a, b, c, d] = h(); console.log(a, b, c, d);
const [p, ...rest] = g(4); console.log(p, rest, log.splice(0));
const [q] = g(5); console.log(q, log.splice(0));
for (const x of g(3)) { if (x === 1) break; } console.log(log.splice(0));
try { for (const x of g(3)) { throw new Error('boom' + x); } } catch (e) { console.log(e.message, log.splice(0)); }
// Generator with handlers in for-of
function* tr() { try { yield 1; yield 2; } catch (e) { log.push('caught'); } finally { log.push('f'); } }
for (const x of tr()) { log.push(x); } console.log(log.splice(0));
for (const x of tr()) { log.push(x); break; } console.log(log.splice(0));
// Patched next after capture does not matter; before capture it does
let GP = Object.getPrototypeOf(h()); while (!Object.prototype.hasOwnProperty.call(GP, 'next')) GP = Object.getPrototypeOf(GP);
const origNext = GP.next;
{
  const it = h();
  const out = [];
  for (const x of it) { out.push(x); GP.next = function () { return { done: true, value: 99 }; }; }
  GP.next = origNext; console.log('captured', out);
}
GP.next = function () { const r = origNext.call(this); log.push('patched'); return r; };
console.log([...h()], log.splice(0).length);
GP.next = origNext;
// Own next on generator instance
{ const it = h(); it.next = () => ({ done: true }); console.log([...it]); }
// Getter for next is read once
{ let reads = 0; const it = h(); Object.defineProperty(it, 'next', { get() { reads++; return origNext; } }); console.log([...it], reads); }
// Patched return seen on early exit
{
  const origRet = GP.return;
  GP.return = function (v) { log.push('ret'); return origRet.call(this, v); };
  const [x] = g(3); for (const y of g(3)) break;
  console.log(x, log.splice(0));
  GP.return = origRet;
}
// Throw from the generator propagates, no return call
function* bad() { yield 1; throw new Error('gen'); }
try { [...bad()]; } catch (e) { console.log(e.message); }
// Exhausted generator
{ const it = h(); [...it]; console.log([...it], Array.from(it)); }
// return inside generator body with finally that yields
function* fy() { try { yield 1; } finally { yield 'f'; } }
console.log([...fy()]); { const [x] = fy(); console.log(x); }
// next() argument is undefined
function* sent() { const v = yield 1; log.push(v); yield 2; }
[...sent()]; console.log(log.splice(0));
// spread into call args, Set/Map ctors, Promise.all, Object.fromEntries
console.log(Math.max(...h()), new Set(h()).size, new Map((function*(){ yield ['k', 1]; })()).get('k'), Object.fromEntries((function*(){ yield ['a', 1]; })()));
function* gen(n) { for (let i = 0; i < n; i++) yield i; }
function* guarded(n) { try { for (let i = 0; i < n; i++) yield i; } finally { log.push(n); } }
let sum = 0;
for (let i = 0; i < 3000; i++) {
  sum += ([...gen(8)][7] ?? 100) + (Array.from(gen(4))[3] ?? 1000);
  const [x = 7, y = 9, ...r] = gen(6); sum += x + y + r.length;
  for (const v of guarded(5)) { if (v === 3) break; sum += v; }
  if (i === 2000) GP.next = function () { return { done: true, value: 0 }; };
}
GP.next = origNext;
console.log(sum, log.length);
