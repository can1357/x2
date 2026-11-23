// JSCallback: every type through C and back, arguments and results, exceptions, closing,
// and threadsafe calls from this thread and from another one.
import { dlopen, CFunction, JSCallback, ptr, read } from "bun:ffi";
const lib = process.env.FFI_FIXTURE;
const fmt = v => (typeof v === "bigint" ? v + "n" : Object.is(v, -0) ? "-0" : typeof v === "string" ? JSON.stringify(v) : String(v));
const values = { char: -5, int8_t: -42, uint8_t: 200, int16_t: -1234, uint16_t: 60000, int32_t: -123456, uint32_t: 4000000000, int64_t: -(2n ** 40n), uint64_t: 2n ** 63n, i64_fast: -12345, u64_fast: 12345, float: 1.5, double: -2.25, bool: true, ptr: 4096, cstring: null };
for (const [name, value] of Object.entries(values)) {
  const echo = new JSCallback(x => x, { args: [name], returns: name });
  const call = new CFunction({ ptr: echo.ptr, args: [name], returns: name });
  const constant = new JSCallback(() => value, { returns: name });
  const callConstant = new CFunction({ ptr: constant.ptr, returns: name });
  let seen;
  const sink = new JSCallback(x => { seen = x; }, { args: [name] });
  new CFunction({ ptr: sink.ptr, args: [name] })(value);
  console.log(name, fmt(call(value)), fmt(callConstant()), fmt(seen), typeof seen);
  echo.close();
  constant.close();
  sink.close();
}
const { symbols: s } = dlopen(lib, {
  call_i32: { args: ["callback", "i32", "i32"], returns: "i32" },
  call_f64: { args: ["function", "f64"], returns: "f64" },
  call_void: { args: ["callback"] },
  call_bool: { args: ["callback", "bool"], returns: "bool" },
  call_cstr: { args: ["callback", "cstring"], returns: "cstring" },
  call_i64: { args: ["callback", "i64"], returns: "i64" },
  call_u64: { args: ["callback", "u64"], returns: "u64" },
  call_ptr: { args: ["callback", "ptr"], returns: "ptr" },
  call_twice: { args: ["callback"], returns: "i32" },
  call_n: { args: ["callback", "i32"], returns: "i32" },
  call_from_thread: { args: ["callback"] },
  call_async: { args: ["callback", "i32"] },
  store_cb: { args: ["callback"] },
  fire_stored: { args: ["i32"] },
});
const add = new JSCallback((a, b) => a + b, { args: ["i32", "i32"], returns: "i32" });
console.log(s.call_i32(add, 2, 3), s.call_i32(add.ptr, 40, 2), s.call_i32(add, 2147483647, 1));
const half = new JSCallback(x => x / 2, { args: ["f64"], returns: "f64" });
console.log(s.call_f64(half, 3), s.call_f64(half.ptr, -1));
let calls = 0;
const bump = new JSCallback(() => { calls++; }, {});
s.call_void(bump);
s.call_void(bump);
console.log("void calls", calls);
const not = new JSCallback(b => !b, { args: ["bool"], returns: "bool" });
console.log(s.call_bool(not, true), s.call_bool(not, false));
const upper = new JSCallback(str => str.toUpperCase(), { args: ["cstring"], returns: "cstring" });
console.log(s.call_cstr(upper, "hello ffi"), s.call_cstr(upper, ""));
const big = new JSCallback(x => x * 2n, { args: ["i64"], returns: "i64" });
console.log(s.call_i64(big, -(2n ** 40n)), s.call_u64(new JSCallback(x => x + 1n, { args: ["u64"], returns: "u64" }), 2n ** 63n));
const view = new Uint8Array([9, 8, 7]);
const first = new JSCallback(p => read.u8(p, 1), { args: ["ptr"], returns: "ptr" });
console.log(s.call_ptr(first, view), s.call_ptr(first, ptr(view)));
const sum = new JSCallback((a, b) => a * 10 + b, { args: ["i32", "i32"], returns: "i32" });
console.log(s.call_twice(sum), s.call_n(new JSCallback(i => i * i, { args: ["i32"], returns: "i32" }), 100));
const thrower = new JSCallback(() => { throw new Error("boom"); }, { args: ["i32", "i32"], returns: "i32" });
try { console.log("did not throw", s.call_twice(thrower)); } catch (e) { console.log("caught", e.message); }
let after = 0;
const counting = new JSCallback(() => { after++; if (after === 1) throw new RangeError("first"); return 5; }, { args: ["i32", "i32"], returns: "i32" });
try { s.call_twice(counting); } catch (e) { console.log("caught", e.name, e.message, "calls", after); }
console.log("after exception", s.call_twice(sum));
const wrong = new JSCallback(() => "nope", { returns: "i32" });
try { console.log(new CFunction({ ptr: wrong.ptr, returns: "i32" })()); } catch (e) { console.log("caught", e.name, e.message); }
const wrongStr = new JSCallback(() => 42, { returns: "cstring" });
console.log(new CFunction({ ptr: wrongStr.ptr, returns: "ptr" })());
try { s.call_void(undefined); } catch (e) { console.log(e.name, e.message); }
const order = [];
const ts = new JSCallback(v => { order.push("callback " + v); }, { args: ["i32"], threadsafe: true });
console.log(ts.threadsafe);
s.call_async(ts, 1);
order.push("after call");
s.call_from_thread(ts);
order.push("after thread");
await new Promise(resolve => setTimeout(resolve, 20));
console.log(order.join(", "));
ts.close();
for (const cb of [add, half, bump, not, upper, big, first, sum, thrower, counting, wrong, wrongStr]) cb.close();
console.log("done");
