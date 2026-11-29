// RUN: %tiers %s
// STDOUT-FILE: errors.bun.out
function inner() { return new Error("boom"); }
console.log(typeof Error.captureStackTrace, Error.captureStackTrace.length, typeof Error.appendStackTrace, Error.appendStackTrace.length, Error.stackTraceLimit, typeof Error.prepareStackTrace, Error.prepareStackTrace.length);
const o = {}; Error.captureStackTrace(o); console.log(typeof o.stack, o.stack.split("\n")[0]);
function F() { Error.captureStackTrace(this, F); } console.log(new F().stack.split("\n")[0]);
const e = inner(); console.log(e.stack.split("\n")[0], e.stack.split("\n").length > 1);
try { Error.appendStackTrace({}, e); } catch (err) { console.log(err.name, err.message); }
const a = new Error("a"), b = new Error("b"); Error.appendStackTrace(a, b); console.log(typeof a.stack, b.stack.split("\n")[0]);
console.log(Error.prepareStackTrace(new Error("m"), []));
try { Error.prepareStackTrace({}, []); } catch (err) { console.log(err.name, err.message); }
console.log(Object.prototype.toString.call(new TypeError("t")), String(new RangeError("r")), new Error("c", { cause: 5 }).cause);
const agg = new AggregateError([1, 2], "m"); console.log(agg.errors.length, agg.message, agg.name);
