// close(): a closed library's functions throw (Bun crashes here) and closing twice is a
// no-op; a closed JSCallback is skipped when C still calls it (Bun runs it until the
// callback object is collected). The expected output is x2's.
import { dlopen, linkSymbols, JSCallback } from "bun:ffi";
const lib = process.env.FFI_FIXTURE;
const opened = dlopen(lib, { add_i32: { args: ["i32", "i32"], returns: "i32" }, store_cb: { args: ["callback"] }, fire_stored: { args: ["i32"] } });
const { add_i32, store_cb, fire_stored } = opened.symbols;
let hot = 0;
for (let i = 0; i < 5000; i++) hot = add_i32(hot, 1);
console.log(hot);
const linked = linkSymbols({ sum: { ptr: add_i32.ptr, args: ["i32", "i32"], returns: "i32" } });
console.log(linked.symbols.sum(1, 2));
linked.close();
try { linked.symbols.sum(1, 2); } catch (e) { console.log(e.name, e.message); }
let seen = 0;
const callback = new JSCallback(v => { seen += v; }, { args: ["i32"] });
store_cb(callback);
fire_stored(5);
callback.close();
fire_stored(7);
console.log("seen", seen, callback.ptr);
// The same callable changes definition inside a callback, between two calls on one trace.
// Keep the original library open so a stale cached entry would return instead of throwing.
const transient = linkSymbols({ inc: { ptr: add_i32.ptr, args: ["i32", "i32"], returns: "i32" } });
const inc = transient.symbols.inc;
const closer = new JSCallback(i => { if (i === 200) transient.close(); }, { args: ["i32"] });
store_cb(closer);
let count = 0;
try {
  for (let i = 0; i < 256; ++i) {
    count = inc(count, 1);
    fire_stored(i);
    count = inc(count, 1);
  }
} catch (e) {
  console.log("callback close", count, e.name);
}
closer.close();
opened.close();
opened.close();
for (const call of [() => add_i32(1, 2), () => fire_stored(1)]) {
  try { console.log(call()); } catch (e) { console.log(e.name, e.message); }
}
let failures = 0;
for (let i = 0; i < 5000; i++) {
  try { add_i32(i, i); } catch { failures++; }
}
console.log("failures", failures, add_i32.name, add_i32.length, typeof add_i32.ptr);
