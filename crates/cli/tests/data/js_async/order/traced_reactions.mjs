// RUN: %tiers %s
// STDOUT: 935 842755 | own own patched patched patched patched patched patched patched patched patched | f250 t250a f260 e260b f0 e00 f1 t11 | f250 t250a f260 e260b t280 e302 e1260 t1271 f271 t2715 f280 t2800 f300 e3006 f301 t3010 f302 t3021 f303 e3032 e3301 c260 c300 c303 | false false true | z
// `then`, `catch` and `finally` called from one hot loop: a pending exact promise only
// stores a reaction, and every receiver that could reach guest code or queue a job
// (settled, an own or patched `then`, a subclass) keeps its semantics mid-loop.
const log = [];
const settlers = [];
function pending() { return new Promise((resolve, reject) => { settlers.push([resolve, reject]); }); }
class Derived extends Promise {}
const original = Promise.prototype.then;
function patched(ok, err) { log.push('patched'); return original.call(this, ok, err); }
const receivers = [];
for (let i = 0; i < 400; i++) {
    let p = pending();
    if (i === 250) p = Promise.resolve('a');
    if (i === 260) p = Promise.reject('b');
    if (i === 271) p.then = function (ok, err) { log.push('own'); return original.call(this, ok, err); };
    if (i === 280) p = new Derived((resolve, reject) => { settlers[i] = [resolve, reject]; });
    receivers.push(p);
}
function guard(p, i) { return p.finally(() => log.push('f' + i)).catch(() => log.push('c' + i)); }
function follow(p, i) { return p.then(v => log.push('t' + i + v), e => log.push('e' + i + e)); }
const results = [];
for (let i = 0; i < receivers.length; i++) {
    if (i === 300) Promise.prototype.then = patched;
    if (i === 303) Promise.prototype.then = original;
    const p = receivers[i];
    results.push(guard(p, i));
    follow(p, i);
}
const sync = log.join(' ');
log.length = 0;
for (let i = 0; i < settlers.length; i++) settlers[i][i % 3 ? 0 : 1](i % 7);
await new Promise(resolve => setTimeout(resolve, 0));
let sum = 0;
for (const entry of log) for (let k = 0; k < entry.length; k++) sum = (sum * 31 + entry.charCodeAt(k)) % 1000003;
const special = log.filter(entry => /2[568]0|271|30[0123]/.test(entry)).join(' ');
const species = [0, 250, 280].map(i => results[i] instanceof Derived).join(' ');
// A non-callable `finally` argument and missing handlers pass the value through.
const last = pending();
const passed = last.finally(1).then().catch(undefined);
settlers.pop()[0]('z');
console.log(log.length, sum, '|', sync, '|', log.slice(0, 8).join(' '), '|', special, '|', species, '|', await passed);
