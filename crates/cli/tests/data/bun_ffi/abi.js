// Argument passing past the register count and every scalar width, both directions
// (Bun's ABI conformance cases, ffi.test.js).
import { dlopen, JSCallback } from "bun:ffi";
const L = process.env.FFI_FIXTURE;
const out = [];
const w = (vals, big = false) => big ? vals.reduce((s, v, i) => s + BigInt(v) * BigInt(i + 1), 0n) : vals.reduce((s, v, i) => s + v * (i + 1), 0);
const s = dlopen(L, {
  abi_i8: { args: ["i8"], returns: "i8" }, abi_u8: { args: ["u8"], returns: "u8" }, abi_i16: { args: ["i16"], returns: "i16" }, abi_u16: { args: ["u16"], returns: "u16" },
  abi_i32: { args: ["i32"], returns: "i32" }, abi_u32: { args: ["u32"], returns: "u32" }, abi_i64: { args: ["i64"], returns: "i64" }, abi_u64: { args: ["u64"], returns: "u64" },
  abi_bool: { args: ["bool"], returns: "bool" }, abi_char: { args: ["char"], returns: "char" }, abi_f32: { args: ["f32"], returns: "f32" }, abi_f64: { args: ["f64"], returns: "f64" },
  abi_sum_i32_x10: { args: Array(10).fill("i32"), returns: "i64" }, abi_sum_i64_x10: { args: Array(10).fill("i64"), returns: "i64" },
  abi_sum_f64_x10: { args: Array(10).fill("f64"), returns: "f64" }, abi_sum_f32_x10: { args: Array(10).fill("f32"), returns: "f64" },
  abi_mix12: { args: ["i32", "f64", "i32", "f64", "i32", "f64", "i32", "f64", "i32", "f64", "i32", "f64"], returns: "f64" },
  abi_mix_i64f64: { args: ["i64", "f64", "i64", "f64", "i64", "f64", "i64", "f64", "i64", "f64"], returns: "i64" },
  abi_sum_u8_x12: { args: Array(12).fill("u8"), returns: "i64" }, abi_sum_i8_x12: { args: Array(12).fill("i8"), returns: "i64" },
  abi_sum_i16_x12: { args: Array(12).fill("i16"), returns: "i64" }, abi_bools_x10: { args: Array(10).fill("bool"), returns: "i32" },
  abi_cb_i32_x10: { args: ["callback", "i32"], returns: "i64" }, abi_cb_f64_x10: { args: ["callback", "f64"], returns: "f64" },
  abi_cb_mix12: { args: ["callback", "i32", "f64"], returns: "f64" }, abi_cb_i64_x10: { args: ["callback", "i64"], returns: "i64" },
}).symbols;
out.push([-128, -1, 0, 1, 127].map(s.abi_i8), [0, 255].map(s.abi_u8), [-32768, 32767].map(s.abi_i16), [65535].map(s.abi_u16), [-2147483648, 2147483647].map(s.abi_i32), [4294967295].map(s.abi_u32));
out.push([-(2n ** 63n), 2n ** 63n - 1n].map(s.abi_i64).join(), [2n ** 64n - 1n].map(s.abi_u64).join(), s.abi_bool(true), s.abi_bool(false), s.abi_char(65), s.abi_f32(3.4028234663852886e38), s.abi_f64(Math.PI));
out.push(s.abi_sum_i32_x10(2147483647, -2147483648, 0, 1, -1, 7, 7, 7, 7, 7), s.abi_sum_i64_x10(1n, -2n, 3n, 2n ** 40n, -(2n ** 40n), 5n, 6n, -7n, 8n, 9n));
const f = [0.5, 1.25, -2.5, 3.125, 4, -5.5, 6.75, 7, 8.5, -9.25];
out.push(s.abi_sum_f64_x10(...f), w(f), s.abi_sum_f32_x10(...f));
out.push(s.abi_mix12(1, 0.5, -3, 1.5, 5, -2.5, 7, 3.5, -9, 4.5, 11, -5.5), s.abi_mix_i64f64(10n, 2, 30n, 4, 50n, 6, 70n, 8, 90n, 10));
out.push(s.abi_sum_u8_x12(255, 1, 128, 0, 200, 3, 17, 254, 99, 42, 7, 250), s.abi_sum_i8_x12(-128, 127, -1, 0, -100, 3, 17, -2, 99, -42, 7, -50), s.abi_sum_i16_x12(-32768, 32767, -1, 0, -1000, 3, 1717, -2, 9999, -4242, 7, -50), s.abi_bools_x10(true, false, true, true, false, false, true, false, true, true));
const cbI = new JSCallback((...a) => a.reduce((t, v, i) => t + BigInt(v) * BigInt(i + 1), 0n), { args: Array(10).fill("i32"), returns: "i64" });
const cbF = new JSCallback((...a) => a.reduce((t, v, i) => t + v * (i + 1), 0), { args: Array(10).fill("f64"), returns: "f64" });
const cbM = new JSCallback((...a) => a.reduce((t, v, i) => t + v * (i + 1), 0), { args: ["i32", "f64", "i32", "f64", "i32", "f64", "i32", "f64", "i32", "f64", "i32", "f64"], returns: "f64" });
const cbL = new JSCallback((...a) => a.reduce((t, v, i) => t + BigInt(v) * BigInt(i + 1), 0n), { args: Array(10).fill("i64"), returns: "i64" });
out.push(s.abi_cb_i32_x10(cbI, 5), s.abi_cb_f64_x10(cbF, 1.5), s.abi_cb_mix12(cbM, 7, 2.5), s.abi_cb_i64_x10(cbL, 2n ** 40n));
for (const o of out) console.log(Array.isArray(o) ? o.map(String).join(" ") : String(o));
