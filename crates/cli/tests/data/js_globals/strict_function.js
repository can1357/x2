// RUN: %tiers %s
// STDOUT-FILE: strict_function.node.out
// Oracle: node --no-warnings strict_function.js (Node 26.2): a `"use strict"` function body
// and a class body are strict even in a sloppy CommonJS file.

function attempt(label, fn) {
  try {
    fn();
    return `${label}: no error`;
  } catch (e) {
    return `${label}: ${e.name}: ${e.message}`;
  }
}

function strictBody() {
  'use strict';
  undeclaredInStrictFunction = 1;
}
console.log(attempt('strict-function', strictBody));
console.log('global after strict function', typeof globalThis.undeclaredInStrictFunction);

function sloppyBody() {
  undeclaredInSloppyFunction = 2;
}
console.log(attempt('sloppy-function', sloppyBody), globalThis.undeclaredInSloppyFunction);

class Fields {
  field = (() => { undeclaredInField = 3; })();
}
console.log(attempt('class-field', () => new Fields()));
console.log('global after class field', typeof globalThis.undeclaredInField);

class Methods {
  method() { undeclaredInMethod = 4; }
  static staticMethod() { undeclaredInStaticMethod = 5; }
}
console.log(attempt('class-method', () => new Methods().method()));
console.log(attempt('class-static', () => Methods.staticMethod()));
console.log(
  'global after class methods',
  typeof globalThis.undeclaredInMethod,
  typeof globalThis.undeclaredInStaticMethod,
);

// An object-literal method is sloppy in sloppy code.
const object = { method() { undeclaredInObjectMethod = 6; } };
console.log(attempt('object-method', () => object.method()), globalThis.undeclaredInObjectMethod);
