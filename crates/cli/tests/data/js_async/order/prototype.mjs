// RUN: %tiers %s
// STDOUT: 1000 2 3 4 5 6 2
function invoke(p) { return p.sample(); }
function read(p) { return p.sample; }
const p = Promise.resolve();
const original = function () { return 1; };
Promise.prototype.sample = original;
let sum = 0;
for (let i = 0; i < 1000; i++) {
    sum += invoke(p);
    if (read(p) !== original) throw new Error('wrong prototype value');
}
Promise.prototype.sample = () => 2;
const replaced = invoke(p);
p.sample = () => 3;
const own = read(p)();
delete p.sample;
const fresh = Promise.resolve();
let calls = 0;
Object.defineProperty(Promise.prototype, 'sample', { configurable: true, get() {
    calls++;
    return () => this === fresh ? 4 : 5;
} });
const getter = invoke(fresh), other = read(p)();
class Derived extends Promise { sample() { return 6; } }
const subclass = invoke(new Derived(resolve => resolve()));
delete Promise.prototype.sample;
console.log(sum, replaced, own, getter, other, subclass, calls);
