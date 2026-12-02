// RUN: --jit=off --baseline=off --gc-verify %s
// RUN: --jit=off --baseline=always %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 %s
// RUN: --jit=on --baseline=on --jit-hotloop=3 --deopt-stress %s

module.exports = {}; // Use the CommonJS source goal on Bun as well as x2.

function check(ok, message) { if (!ok) throw new Error(message); }
function read() { return this; }
const realm = globalThis;
const object = {};
check(read() === realm && read.call() === realm && read.call(undefined) === realm, 'omitted or undefined receiver');
check(read.call(null) === realm && read.apply(null) === realm, 'null receiver');
check(read.bind(null)() === realm && read.bind(undefined).call(object) === realm, 'bound nullish receiver');
const instance = new class {};
const native = new Map();
check(read.call(object) === object && read.call(instance) === instance && read.call(native) === native,
      'ordinary objects, class instances and native objects keep their identity');
check(read.bind(5)().valueOf() === 5 && read.bind(5)() instanceof Number, 'bound primitive receiver');
const n = read.call(5);
const s = read.apply('abc');
const b = Reflect.apply(read, false, []);
check(n instanceof Number && n.valueOf() === 5 && n !== read.call(5), 'fresh Number wrapper');
check(s instanceof String && s.valueOf() === 'abc' && s[1] === 'b', 'String wrapper');
check(b instanceof Boolean && b.valueOf() === false, 'Boolean wrapper');
realm.globalThis = object;
check(read() === realm, 'nullish binding is independent of the globalThis property');
realm.globalThis = realm;
const vm = require('node:vm');
const context = vm.createContext({});
const otherGlobal = vm.runInContext('this', context);
const foreign = vm.runInContext('(function () { return this; })', context);
check(otherGlobal !== realm && foreign() === otherGlobal && foreign.call(null) === otherGlobal,
      'nullish receivers use the callee realm');

function capture(value = this) { return () => this === value && value; }
const captured = capture.call(7);
const saved = captured.call(null);
check(saved instanceof Number && saved.valueOf() === 7 && captured.call(object) === saved,
      'parameter defaults and lexical this share one wrapper');
function* readTwice() { yield this; return this; }
const reader = readTwice.call(true);
const first = reader.next().value;
check(first instanceof Boolean && first.valueOf() === true && reader.next().value === first,
      'a suspended function retains the same wrapper');
const outerThis = this;
check((() => this).apply(object) === outerThis, 'top-level arrow retains lexical this');
function direct() { return eval('this'); }
check(direct.call(null) === realm && direct.call(4) instanceof Number, 'direct eval sees caller this');

const dynamic = Function('return this');
const strict = Function('"use strict"; return this');
check(dynamic.apply(null) === realm && dynamic.call(true) instanceof Boolean, 'Function constructor is sloppy by default');
check(strict() === undefined && strict.call(5) === 5 && strict.apply(null) === null, 'Function constructor strict directive');
const indirect = (0, eval)('(function() { return this })');
const indirectStrict = (0, eval)('"use strict"; (function() { return this })');
check(indirect() === realm && indirect.call('x') instanceof String, 'indirect eval creates a sloppy function');
check(indirectStrict() === undefined && indirectStrict.call(5) === 5, 'indirect eval inherits its strict directive');

let assigned;
const descriptors = {
    get receiver() { return this; },
    set receiver(value) { assigned = this; },
};
Object.defineProperty(Number.prototype, 'receiver', Object.getOwnPropertyDescriptor(descriptors, 'receiver'));
const five = 5;
five.receiver = 0;
check(five.receiver instanceof Number && assigned instanceof Number && assigned.valueOf() === five,
      'sloppy getter and setter on a primitive');
Object.defineProperty(Number.prototype, 'computedMethod', {
    get() {
        const receiver = this;
        return function () { return receiver.valueOf() + this.valueOf(); };
    },
});
check(five.computedMethod() === 10, 'method lookup invokes the getter with the primitive receiver');
function stringIndexMiss(text, key) {
    let last;
    for (let i = 0; i < 40; ++i) last = text[key];
    return last;
}
check(stringIndexMiss('x', 99) === undefined, 'hot string miss with no inherited index');
for (const prototype of [String.prototype, Object.prototype]) {
    let reads = 0;
    Object.defineProperty(prototype, '99', {
        configurable: true,
        get() { ++reads; return this; },
    });
    const inherited = stringIndexMiss('x', 99);
    check(inherited instanceof String && inherited.valueOf() === 'x' && reads === 40,
          'adding an indexed getter invalidates a hot string miss');
    delete prototype[99];
    check(stringIndexMiss('x', 99) === undefined, 'deleting the getter restores the miss');
}
Object.defineProperty(String.prototype, '4', Object.getOwnPropertyDescriptor(descriptors, 'receiver'));
const short = 'a';
short[4] = 0;
check(short[4] instanceof String && assigned.valueOf() === short, 'inherited indexed getter and setter');
const long = 'abcde';
check(long[4] === 'e', 'virtual own String index shadows the getter');
class Strict {
    method() { return this; }
    get receiver() { return this; }
    set receiver(value) { assigned = this; }
}
check(Strict.prototype.method.call(null) === null && Strict.prototype.method.call(five) === five, 'class methods are strict');
Object.defineProperty(Boolean.prototype, 'receiver', Object.getOwnPropertyDescriptor(Strict.prototype, 'receiver'));
const flag = false;
flag.receiver = 0;
check(flag.receiver === false && assigned === false, 'class getter and setter keep primitive receivers');
[0].forEach(function () { assigned = this; }, five);
check(assigned instanceof Number && assigned.valueOf() === five, 'callback thisArg');
const callbackResult = [];
[callbackResult].forEach(Function('result', '"use strict"; result.push(this)'), flag);
check(callbackResult[0] === false, 'strict callback keeps a primitive thisArg');
String.prototype.receiver = read;
const method = 'abc'.receiver();
check(method instanceof String && method.valueOf() === 'abc', 'method called on a primitive');

function directLoop() {
    let total = 0;
    for (let i = 0; i < 40; ++i) {
        total += read() === realm && foreign.call(null) === otherGlobal ? 1 : 0;
    }
    return total;
}
function callLoop() {
    let total = 0;
    for (let i = 0; i < 40; ++i) total += typeof read.call(i) === 'object' ? 1 : 0;
    return total;
}
function applyLoop() {
    const args = [];
    let total = 0;
    for (let i = 0; i < 40; ++i) {
        total += read.apply(null, args) === realm ? 1 : 0;
        total += typeof Reflect.apply(read, i, args) === 'object' ? 1 : 0;
    }
    return total;
}
function changingReceiver() {
    const args = [];
    let total = 0;
    for (let i = 0; i < 60; ++i) {
        const receiver = i < 20 ? instance : i < 40 ? null : i;
        const actual = read.apply(receiver, args);
        total += (i < 20 ? actual === instance : i < 40 ? actual === realm : actual instanceof Number) ? 1 : 0;
    }
    return total;
}
check(directLoop() === 40 && callLoop() === 40 && applyLoop() === 80 && changingReceiver() === 60,
      'hot direct calls, call, apply and Reflect.apply agree');
function stringIndexes(wide, short) {
    let count = 0;
    for (let i = 0; i < 40; ++i) {
        const word = i < 20 ? wide : short;
        const value = word[4];
        count += (i < 20 ? value === 'c' : value.valueOf() === short) ? 1 : 0;
    }
    return count;
}
check(stringIndexes('😀abc', short) === 40, 'own string characters can become inherited getters on a hot path');

// STDOUT: sloppy this ok
console.log('sloppy this ok');
