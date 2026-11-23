// Hot loops over FFI calls, so compiled code takes the typed entries (ABI-direct symbols,
// wrapper entries, read.*, ptr) and the results must match the interpreter's.
import { dlopen, ptr, read, JSCallback, toArrayBuffer, CString } from "bun:ffi";
const lib = process.env.FFI_FIXTURE;
const { symbols: s, close } = dlopen(lib, {
  add_i32: { args: ["i32", "i32"], returns: "i32" },
  add_f64: { args: ["f64", "f64"], returns: "f64" },
  add_f32: { args: ["f32", "f32"], returns: "f32" },
  id_u8: { args: ["u8"], returns: "u8" },
  id_i8: { args: ["i8"], returns: "i8" },
  id_bool: { args: ["bool"], returns: "bool" },
  id_i64: { args: ["i64"], returns: "i64" },
  id_u64: { args: ["u64_fast"], returns: "u64_fast" },
  id_ptr: { args: ["ptr"], returns: "ptr" },
  get_counter: { returns: "i32" },
  bump: {},
  call_i32: { args: ["callback", "i32", "i32"], returns: "i32" },
  sum_view: { args: ["buffer", "buffer_length"], returns: "u64" },
});
let a = 0, f = 0, g = 0, u = 0, b = 0, big = 0n, fast = 0, p = 0;
for (let i = 0; i < 20000; i++) {
  a = s.add_i32(a, i);
  f = s.add_f64(f, i * 0.5);
  g = s.add_f32(g, 0.25);
  u += s.id_u8(i) + s.id_i8(i);
  if (s.id_bool(i % 3 === 0)) b++;
  if (i % 1000 === 0) big += s.id_i64(i);
  fast += s.id_u64(i);
  p += s.id_ptr(i + 1) - 1;
  s.bump();
}
console.log(a, f, g, u, b, big, fast, p, s.get_counter());
const bytes = new Uint8Array(256);
for (let i = 0; i < 256; i++) bytes[i] = i;
const base = ptr(bytes);
let r = 0, offsets = 0;
for (let i = 0; i < 20000; i++) {
  r += read.u8(base, i & 255) + read.i8(base, i & 255) + read.u16(base, i & 127) + read.i32(base, i & 63);
  offsets += ptr(bytes, i & 255) - base;
}
console.log(r, offsets, Number(read.u64(base, 8)), read.f64(base, 0));
const triple = new JSCallback((x, y) => x * 3 + y, { args: ["i32", "i32"], returns: "i32" });
let c = 0;
for (let i = 0; i < 5000; i++) c = (c + s.call_i32(triple, i, 1)) | 0;
console.log(c);
let thrown = 0;
const sometimes = new JSCallback(x => { if (x % 997 === 0) throw new Error("x" + x); return x; }, { args: ["i32", "i32"], returns: "i32" });
for (let i = 1; i < 5000; i++) {
  try { s.call_i32(sometimes, i, 0); } catch (e) { thrown++; }
}
console.log("thrown", thrown);
let views = 0;
for (let i = 1; i < 2000; i++) views += Number(s.sum_view(bytes.subarray(0, i & 255), bytes.subarray(0, i & 255)));
console.log(views);
let strings = 0;
const text = new TextEncoder().encode("hello world\0");
for (let i = 0; i < 2000; i++) strings += new CString(ptr(text), i % 5, 3).length + toArrayBuffer(ptr(text), 0, 1 + (i % 4)).byteLength;
console.log(strings);
triple.close();
sometimes.close();
close();
