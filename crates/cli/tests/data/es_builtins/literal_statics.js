// RUN: %tiers %s
// STDOUT-FILE: literal_statics.bun.out
const Original = RegExp;
let escaped = 0;
globalThis.RegExp = function () { escaped++; throw new Error('global called'); };
function fresh() { return /a/g; }
const first = fresh();
first.lastIndex = 2;
first.extra = 'only on first';
let freshCount = 0;
for (let i = 0; i < 400; i++) {
    const next = fresh();
    if (next !== first && next instanceof Original && next.lastIndex === 0 && !('extra' in next) && next.test('a')) freshCount++;
}
console.log('fresh', freshCount, first.lastIndex, escaped);
globalThis.RegExp = Original;

function sum() {
    let n = 0;
    for (let i = 0; i < 400; i++) n += Number.parseFloat('2.5');
    return n;
}
function read() {
    let f;
    for (let i = 0; i < 400; i++) f = Number.parseFloat;
    return f;
}
const desc = Object.getOwnPropertyDescriptor(Number, 'parseFloat');
console.log('original', sum(), read() === parseFloat);
Number.parseFloat = function () { return this === Number ? 3 : 4; };
console.log('replaced', sum(), read()());
let gets = 0;
Object.defineProperty(Number, 'parseFloat', { configurable: true, get() { gets++; return () => 5; } });
console.log('accessor', sum(), read()(), gets);
delete Number.parseFloat;
console.log('deleted', read() === undefined);
Object.defineProperty(Number, 'parseFloat', desc);
console.log('restored', sum(), read() === parseFloat);

// Namespace wrapper, constant data, and receiver-aware native class method.
const originalChar = String.fromCharCode;
function chars() {
    let out = '';
    for (let i = 0; i < 40; i++) out += String.fromCharCode(65);
    return out;
}
console.log('wrapper', chars().length);
String.fromCharCode = () => 'bc';
console.log('wrapper replaced', chars().length);
String.fromCharCode = originalChar;
class Derived extends Array {}
function from(C) { return C.from([2, 3]); }
let derived = 0;
for (let i = 0; i < 200; i++) {
    if (from(i % 2 ? Derived : Array) instanceof Derived) derived++;
}
console.log('class receiver', derived, Number.MAX_SAFE_INTEGER === 9007199254740991);

const narrow = '\u000b\u00a0\tAbc\r\f';
console.log('trim', narrow.trim().toUpperCase(), '\u0085'.trim().length, '\u001c'.trim().length);
console.log('units', '😀'.slice(1, 2).charCodeAt(0), 'x'.padStart(3, 'ab'), 'abc'.at(-2));
