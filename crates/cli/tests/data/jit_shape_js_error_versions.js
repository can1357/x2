// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --baseline=off %s
// RUN: --jit=on --baseline=on %s
// RUN: --jit=on --baseline=on --jit-hotloop=3 %s
// STDOUT-FILE: jit_shape_js_error_versions.js.out

// Errors built, thrown, caught and tested by class in loops, while the program changes what
// the interpreter remembers about the classes involved: every line is node's under every
// tier.
const out = [];
function note(name, f) {
  try {
    out.push(name + "=" + f());
  } catch (err) {
    out.push(name + "!" + (err && err.constructor && err.constructor.name) + ":" + (err && err.message));
  }
}
const N = 3000;
const lines = (e) => (typeof e.stack === "string" ? e.stack.split("\n").length : -1);
function deep(k) {
  return k ? deep(k - 1) : new RangeError("d");
}

note("plain", () => {
  let n = 0;
  for (let i = 0; i < N; i++) {
    try {
      throw new RangeError(i);
    } catch (e) {
      if (e instanceof RangeError) n += e.message.length;
    }
  }
  return n;
});
note("no-message", () => {
  let n = 0;
  for (let i = 0; i < N; i++) {
    const e = i & 1 ? new TypeError() : new Error(undefined);
    n += e.message.length + (Object.hasOwn(e, "message") ? 1 : 0) + (e instanceof Error ? 2 : 0);
  }
  return n;
});
note("cause", () => {
  let n = 0;
  for (let i = 0; i < N; i++) {
    const e = new Error("m" + (i & 3), { cause: i });
    n += e.cause + e.message.length;
  }
  return n;
});
note("called", () => {
  let n = 0;
  for (let i = 0; i < N; i++) {
    const e = i & 1 ? RangeError("m" + (i & 7)) : Reflect.construct(RangeError, ["mm"]);
    n += e.message.length + (e instanceof RangeError ? 1 : 0);
  }
  return n;
});
note("subclass", () => {
  class E2 extends RangeError {
    constructor(m) {
      super(m);
      this.extra = 1;
    }
  }
  let n = 0;
  for (let i = 0; i < N; i++) {
    try {
      throw new E2("x" + (i & 1));
    } catch (e) {
      n += (e instanceof E2 ? 1 : 0) + (e instanceof RangeError ? 2 : 0) + (e instanceof TypeError ? 4 : 0);
      n += e.extra + e.message.length;
    }
  }
  return n;
});
note("every-class", () => {
  let n = 0;
  const kinds = [RangeError, TypeError, SyntaxError, Error, EvalError, URIError, ReferenceError];
  for (let i = 0; i < N; i++) {
    try {
      throw new kinds[i % 7]("k" + i);
    } catch (e) {
      n += (e instanceof RangeError ? 1 : 0) + (e instanceof TypeError ? 2 : 0) + (e instanceof Error ? 4 : 0);
      n += e instanceof SyntaxError ? 8 : 0;
    }
  }
  return n;
});
note("thrown-values", () => {
  let n = 0;
  const things = [1, "s", null, undefined, { a: 1 }, [1, 2], new RangeError("r"), Symbol.iterator, 2n, () => 1, new Map()];
  for (let i = 0; i < N; i++) {
    try {
      throw things[i % things.length];
    } catch (e) {
      n += (e instanceof RangeError ? 1 : 0) + (e instanceof Object ? 2 : 0) + (e instanceof Error ? 4 : 0);
      n += (typeof e).length;
    }
  }
  return n;
});
note("runtime-errors", () => {
  let n = 0;
  const nothing = null;
  for (let i = 0; i < N; i++) {
    try {
      if (i % 3 === 0) nothing.x;
      else if (i % 3 === 1) missing();
      else throw new TypeError("mine");
    } catch (e) {
      n += (e instanceof TypeError ? 1 : 0) + (e instanceof ReferenceError ? 2 : 0) + (e instanceof Error ? 4 : 0);
      n += e instanceof RangeError ? 8 : 0;
    }
  }
  return n;
});
note("generator-return", () => {
  let caught = 0;
  let closed = 0;
  function* g() {
    try {
      yield 1;
      yield 2;
    } catch (e) {
      caught++;
    } finally {
      closed++;
    }
  }
  for (let i = 0; i < 600; i++) {
    try {
      throw new RangeError("warm");
    } catch (e) {
      caught += e instanceof RangeError ? 0 : 1;
    }
    const it = g();
    it.next();
    if (i & 1) it.return(5);
    else {
      try {
        it.throw(new RangeError("in"));
      } catch (e) {
        caught += 100;
      }
    }
  }
  return caught + "/" + closed;
});

// The stack limit changes while a loop keeps constructing.
note("limit-assign", () => {
  const previous = Error.stackTraceLimit;
  const seen = [];
  for (let i = 0; i < 60; i++) {
    if (i === 20) Error.stackTraceLimit = 2;
    if (i === 40) Error.stackTraceLimit = 0;
    if (i % 10 === 9) seen.push(lines(deep(14)));
  }
  Error.stackTraceLimit = previous;
  seen.push(lines(deep(14)));
  return seen.join(",");
});
note("limit-define", () => {
  const previous = Error.stackTraceLimit;
  const seen = [];
  for (let i = 0; i < 60; i++) {
    if (i === 20) Object.defineProperty(Error, "stackTraceLimit", { value: 3, writable: true, configurable: true, enumerable: true });
    if (i === 40) Reflect.set(Error, "stackTraceLimit", 1);
    if (i === 50) Object.assign(Error, { stackTraceLimit: 4.9 });
    if (i % 10 === 9) seen.push(lines(deep(14)));
  }
  Error.stackTraceLimit = previous;
  seen.push(lines(deep(14)));
  return seen.join(",");
});

// Errors built from one stack share nothing a program can see.
note("independent", () => {
  function make() {
    return new RangeError("same");
  }
  const all = [];
  for (let i = 0; i < 50; i++) all.push(make());
  const [a, b] = all;
  a.message = "changed";
  Object.defineProperty(b, "message", { enumerable: true, value: "b" });
  a.stack = "mine";
  delete all[2].message;
  const first = [all[3].message, Object.keys(b).join("|"), Object.keys(all[3]).length, b.stack === all[3].stack];
  return first.concat([typeof all[3].stack, all[2].message === "", a.stack, all[4].stack.split("\n")[0]]).join(",");
});
note("deleted-message", () => {
  let n = 0;
  for (let i = 0; i < 400; i++) {
    const e = new RangeError("gone" + i);
    if (i % 3 === 0) delete e.message;
    if (i % 3 === 1) Object.defineProperty(e, "message", { enumerable: true });
    if (i % 6 === 1) delete e.message;
    if (i % 12 === 0) e.message = "again";
    n += e.message.length + Object.keys(e).length * 100 + (Object.hasOwn(e, "message") ? 10000 : 0);
    n += JSON.stringify(e).length;
  }
  return n;
});
note("call-sites", () => {
  function one() {
    return new Error("1");
  }
  function two() {
    return new Error("2");
  }
  const names = new Set();
  for (let i = 0; i < 40; i++) {
    const frame = (i & 1 ? one() : two()).stack.split("\n")[1];
    names.add(frame.replace(/^\s*at /, "").replace(/ \(.*$/, ""));
  }
  return [...names].sort().join("|");
});
note("capture", () => {
  const errors = [];
  for (let i = 0; i < 20; i++) errors.push(new RangeError("c" + i));
  Error.captureStackTrace(errors[0]);
  return [lines(errors[0]) > 1, lines(errors[1]) > 1, errors[1].stack.split("\n")[0]].join(",");
});

// `instanceof` follows every change that can alter its answer.
note("has-instance-late", () => {
  class K extends Error {}
  let n = 0;
  for (let i = 0; i < N; i++) {
    const e = i & 1 ? new K("k") : new RangeError("r");
    if (i === 2000) Object.defineProperty(K, Symbol.hasInstance, { value: () => true, configurable: true });
    n += e instanceof K ? 1 : 0;
    if (i === 2500) delete K[Symbol.hasInstance];
  }
  return n;
});
note("has-instance-builtin", () => {
  let n = 0;
  for (let i = 0; i < N; i++) {
    const e = new TypeError("t");
    if (i === 1000) Object.defineProperty(RangeError, Symbol.hasInstance, { value: (v) => v instanceof TypeError, configurable: true });
    n += e instanceof RangeError ? 1 : 0;
    if (i === 2000) delete RangeError[Symbol.hasInstance];
  }
  return n;
});
note("reparent-class", () => {
  class A extends Error {}
  class B extends Error {}
  let n = 0;
  for (let i = 0; i < N; i++) {
    const e = new A("a");
    if (i === 1500) Object.setPrototypeOf(A.prototype, B.prototype);
    n += (e instanceof B ? 1 : 0) + (e instanceof A ? 2 : 0) + (e instanceof Error ? 4 : 0);
  }
  return n;
});
note("reparent-instance", () => {
  class A extends Error {}
  class B extends Error {}
  let n = 0;
  for (let i = 0; i < N; i++) {
    const e = new A("a");
    if (i > 1500 && i & 1) Object.setPrototypeOf(e, B.prototype);
    n += (e instanceof B ? 1 : 0) + (e instanceof A ? 2 : 0);
  }
  return n;
});
note("right-operands", () => {
  let n = 0;
  const rhs = [RangeError, Error, Object, Function, Array, Map, class Z {}, function F() {}];
  for (let i = 0; i < N; i++) {
    const e = i & 1 ? new RangeError("r") : { plain: 1 };
    n += e instanceof rhs[i % rhs.length] ? 1 : 0;
  }
  return n;
});

// The class itself changes while a loop constructs it.
note("patched-class", () => {
  let n = 0;
  const saved = Object.getOwnPropertyDescriptor(EvalError.prototype, "name");
  for (let i = 0; i < N; i++) {
    if (i === 1000) EvalError.prototype.name = "Patched";
    if (i === 1500) EvalError.prototype.extra = 7;
    const e = new EvalError("m" + (i & 1));
    n += String(e).length + e.name.length + (e.extra || 0);
    if (i === 2000) {
      delete EvalError.prototype.extra;
      Object.defineProperty(EvalError.prototype, "name", saved);
    }
  }
  return n;
});
note("message-kinds", () => {
  let n = 0;
  const messages = [1, 2.5, "s", true, null, undefined, -0, NaN, 1e21, 12345678901234567890n];
  for (let i = 0; i < N; i++) {
    const e = new RangeError(messages[i % messages.length]);
    n += e.message.length + (Object.hasOwn(e, "message") ? 1 : 0);
  }
  return n;
});
note("object-message", () => {
  let calls = 0;
  const m = {
    toString() {
      calls++;
      return "obj" + calls;
    },
  };
  let n = 0;
  for (let i = 0; i < 300; i++) n += new RangeError(m).message.length;
  return n + "/" + calls;
});
note("rethrow", () => {
  let n = 0;
  for (let i = 0; i < N; i++) {
    try {
      try {
        throw new RangeError("inner" + (i & 1));
      } catch (e) {
        if (i & 2) throw new TypeError("outer", { cause: e });
        throw e;
      }
    } catch (e) {
      n += (e instanceof TypeError ? e.cause.message.length : e.message.length) + (e instanceof RangeError ? 1 : 0);
    }
  }
  return n;
});
note("finally-return", () => {
  function f(i) {
    try {
      if (i & 1) throw new RangeError("f");
      return 1;
    } catch (e) {
      return e instanceof RangeError ? 2 : 3;
    } finally {
      if (i % 5 === 0) return 7;
    }
  }
  let n = 0;
  for (let i = 0; i < N; i++) n += f(i);
  return n;
});
console.log(out.join("\n"));
