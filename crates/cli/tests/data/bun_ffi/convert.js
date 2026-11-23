// Argument and result conversions of every FFI type, as Bun's engine does them.
import { dlopen, ptr } from "bun:ffi";
const lib = process.env.FFI_FIXTURE;
const T = ["char", "i8", "u8", "i16", "u16", "i32", "u32", "i64", "u64", "f32", "f64", "bool", "ptr", "cstr"];
const decl = { char: "char", i8: "i8", u8: "u8", i16: "i16", u16: "u16", i32: "i32", u32: "u32", i64: "i64", u64: "u64", f32: "f32", f64: "f64", bool: "bool", ptr: "ptr", cstr: "ptr" };
const syms = {};
for (const t of T) syms["id_" + t] = { args: [decl[t]], returns: decl[t] };
const { symbols } = dlopen(lib, syms);
const fast = dlopen(lib, {
  id_i64: { args: ["i64_fast"], returns: "i64_fast" },
  id_u64: { args: ["u64_fast"], returns: "u64_fast" },
  id_cstr: { args: ["cstring"], returns: "cstring" },
  id_ptr: { args: ["function"], returns: "function" },
}).symbols;
const fmt = v => (typeof v === "bigint" ? v + "n" : typeof v === "string" ? JSON.stringify(v) : Object.is(v, -0) ? "-0" : String(v));
const show = v =>
  typeof v === "symbol" ? "Symbol" : v instanceof Uint8Array ? "u8arr" : Array.isArray(v) ? `[${v}]` : typeof v === "object" && v ? (v.valueOf !== Object.prototype.valueOf ? "{valueOf}" : "{}") : fmt(v);
const inputs = [0, -0, 1, -1, 1.5, -1.5, 127, 128, 255, 256, -129, 32767, 32768, 65535, 65536, 2 ** 31 - 1, 2 ** 31, 2 ** 32 - 1, 2 ** 32, 2 ** 46, 2 ** 53, 2 ** 53 + 2, 2 ** 63, 2 ** 64, -(2 ** 63), 1e300, -1e300, NaN, Infinity, -Infinity, true, false, null, undefined, 3n, -3n, 2n ** 64n + 5n, -(2n ** 63n), "5", "", {}, { valueOf() { return 9; } }, [], [7], Symbol("s"), new Uint8Array(4)];
for (const t of T) {
  const f = symbols["id_" + t];
  const row = [];
  for (const v of inputs) {
    try {
      let r = f(v);
      if (v instanceof Uint8Array && (t === "ptr" || t === "cstr")) r = r === ptr(v);
      row.push(show(v) + "=>" + fmt(r));
    } catch (e) {
      row.push(show(v) + "=>!" + e.constructor.name + ":" + e.message);
    }
  }
  console.log(t + ": " + row.join(" | "));
}
const numeric = [0, 1, -1, 2 ** 52, 2 ** 53 - 1, 2 ** 53, 2 ** 60, -(2 ** 53), 5n, 2n ** 63n, 2n ** 64n - 1n, null, undefined, "abc", ""];
for (const [n, f] of Object.entries(fast)) {
  const row = [];
  // A cstring result is read as a string, so only real strings (or null) go through it.
  for (const v of n === "id_cstr" ? ["abc", "", "héllo", null, undefined, new TextEncoder().encode("hi\0")] : numeric) {
    try {
      let r = f(v);
      if (n === "id_cstr" && typeof r !== "string") r = typeof r + ":" + r;
      row.push(show(v) + "=>" + fmt(r));
    } catch (e) {
      row.push(show(v) + "=>!" + e.constructor.name + ":" + e.message);
    }
  }
  console.log(n + "(fast): " + row.join(" | "));
}
const s = dlopen(lib, {
  hello: { returns: "cstring" }, nullstr: { returns: "cstring" }, latin1: { returns: "cstring" }, utf8: { returns: "cstring" },
  str_len: { args: ["cstring"], returns: "u64" },
  sum_bytes: { args: ["buffer", "u64"], returns: "u64" },
  sum_view: { args: ["buffer", "buffer_length"], returns: "u64" },
  add_i32: { args: ["i32", "i32"], returns: "i32" }, add_f32: { args: ["f32", "f32"], returns: "f32" },
  add_f64: { args: ["f64", "f64"], returns: "f64" }, add_i64: { args: ["i64", "i64"], returns: "i64" },
  sum12: { args: ["i32", "i64", "f64", "f32", "i8", "u8", "i16", "u16", "u32", "u64", "bool", "f64"], returns: "i64" },
  bump: {}, get_counter: { returns: "i32" },
}).symbols;
console.log(s.hello(), s.nullstr(), JSON.stringify(s.latin1()), JSON.stringify(s.utf8()));
console.log(s.str_len("héllo"), s.str_len(""), s.str_len(null), s.str_len(new TextEncoder().encode("abc\0")));
const bytes = new Uint8Array([1, 2, 3, 4, 250]);
console.log(s.sum_bytes(bytes, 5), s.sum_bytes(bytes.subarray(1), 2), s.sum_view(bytes, bytes), s.sum_view(new DataView(bytes.buffer, 1, 2), new DataView(bytes.buffer, 1, 2)));
for (const bad of [() => s.sum_bytes(bytes.buffer, 1), () => s.sum_bytes(null, 1), () => s.sum_view(bytes, 5), () => s.str_len(true), () => s.str_len({})]) {
  try { console.log(bad()); } catch (e) { console.log(e.constructor.name, e.message); }
}
console.log(s.add_i32(2147483647, 1), s.add_f32(0.1, 0.2), s.add_f64(0.1, 0.2), s.add_i64(2n ** 62n, 2n ** 62n));
console.log(s.sum12(1, 2n, 3.9, 4.5, -5, 250, -7, 65000, 4e9, 10n, true, 12.2));
console.log(s.bump(), s.bump(), s.get_counter());
console.log(s.add_i32.length, s.sum12.length, s.add_i32.name, typeof s.add_i32.ptr, s.add_i32.native === s.add_i32);
