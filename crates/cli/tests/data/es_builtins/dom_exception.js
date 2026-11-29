// RUN: %tiers %s
// STDOUT-FILE: dom_exception.bun.out
// Oracle: bun 1.4.4 and node 26.2 print this identically (`bun dom_exception.js`).
//
// `DOMException` is a WebIDL interface: its prototype holds `constructor` as a hidden data
// property and `name`/`message`/`code` accessors, and an instance answers them from its
// fields. The instance read must reach that prototype (a subclass's own accessors shadow it),
// not fall through to `Object.prototype.constructor`.

const e = new DOMException('m', 'DataError');
const d = Object.getOwnPropertyDescriptor(DOMException.prototype, 'constructor');
console.log(
  d.value === DOMException,
  DOMException.prototype.constructor === DOMException,
  Reflect.get(Object.getPrototypeOf(e), 'constructor') === DOMException,
  e.constructor === DOMException,
  e.constructor.name,
);

console.log(e.name, e.code, e.message, e instanceof Error, e instanceof DOMException);
console.log(Object.prototype.toString.call(e));
console.log(String(e), `${e}`);

class Data extends DOMException {}
console.log(new Data('a').constructor === Data, new Data('a') instanceof DOMException, new Data('a').name, new Data('a').message);

class Named extends DOMException {
  get name() {
    return 'Custom';
  }
}
console.log(new Named('n').name, new Named('n').message, new Named('n') instanceof DOMException, new Named('n').constructor === Named);
console.log(new TypeError('x').constructor === TypeError, new RangeError().constructor.name, new Error('y').constructor === Error);

let sum = 0;
for (let i = 0; i < 20000; i++) {
  const ex = new DOMException('m' + i, 'DataError');
  sum += ex.constructor === DOMException ? 1 : 0;
  sum += ex.name === 'DataError' ? 1 : 0;
  sum += ex.code === 0 ? 1 : 0;
}
console.log('hot', sum);
