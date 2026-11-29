// RUN: --jit=off --baseline=off %s
// RUN: --baseline=always %s
// RUN: --jit=on --jit-hotloop=3 %s
// STDOUT-FILE: js_async_iteration.out

const out = [];
let tick = 0;
(function ticker(n) { if (n) Promise.resolve().then(() => { tick++; ticker(n - 1); }); })(12);
const at = (label, p) => p.then(v => out.push(`${label}@${tick} ${JSON.stringify(v)}`), e => out.push(`${label}@${tick} E ${e && e.message || e}`));
async function* g2() { try { yield 1; } finally { out.push('finally@' + tick); } }
const i2 = g2(); at('next', i2.next()); at('return', i2.return(7)); at('after', i2.next());
(async () => { for await (const x of [1, Promise.resolve(2)]) out.push(`sync ${x}@${tick}`); out.push('sync done@' + tick); })();
const ai = { [Symbol.asyncIterator]() { let n = 0; return { next() { n++; return Promise.resolve({ value: n, done: n > 2 }); }, return() { out.push('ai return@' + tick); return Promise.resolve({ done: true }); } }; } };
(async () => { for await (const x of ai) out.push(`ai ${x}@${tick}`); for await (const x of ai) { out.push(`brk ${x}@${tick}`); break; } })();
const it = { i: 0, [Symbol.iterator]() { return this; }, next() { this.i++; return this.i === 1 ? { value: Promise.reject(new Error('r')), done: false } : { value: 2, done: this.i > 2 }; }, return() { out.push('sync return@' + tick); return {}; } };
(async () => { try { for await (const x of it) out.push('x ' + x); } catch (e) { out.push(`caught ${e.message}@${tick}`); } })();
async function* inner() { try { const a = yield 1; out.push('got ' + a); return 'inner-ret'; } finally { out.push('inner finally'); } }
async function* outer() { const r = yield* inner(); out.push('result ' + r); }
(async () => { const o = outer(); await o.next('x'); await o.next('A'); const o2 = outer(); await o2.next(); out.push(JSON.stringify(await o2.return('R'))); })();
async function* catcher() { try { yield 1; } catch (e) { yield 'recovered ' + e; } }
async function* outer2() { yield* catcher(); }
(async () => { const o = outer2(); await o.next(); out.push(JSON.stringify(await o.throw('X'))); })();
setTimeout(() => console.log(out.join('\n')), 5);
