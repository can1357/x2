// ptr, read.*, toArrayBuffer, toBuffer and CString over raw memory.
import { dlopen, ptr, read, toArrayBuffer, toBuffer, CString } from "bun:ffi";
const lib = process.env.FFI_FIXTURE;
const { symbols: s } = dlopen(lib, {
  make_buf: { args: ["u64"], returns: "ptr" },
  free_buf: { args: ["ptr"] },
  dealloc_ptr: { returns: "ptr" },
  freed_count: { returns: "i32" },
  fill_bytes: { args: ["ptr", "u64", "u8"] },
});
const bytes = new Uint8Array([1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16]);
const p = ptr(bytes);
const privateBytes = new Uint8Array(16);
privateBytes[1] = 77;
const privatePtr = ptr(privateBytes);
const exposed = new Uint8Array(privateBytes.buffer);
exposed[1] = 55;
if (ptr(exposed) !== privatePtr || read.u8(privatePtr, 1) !== 55) {
  throw new Error("FFI pointer changed after ArrayBuffer publication");
}
console.log(typeof p, ptr(bytes, 4) - p, ptr(bytes, 16) - p, ptr(bytes, null) === p, ptr(bytes, 1.9) - p, ptr(new Float64Array(2), 8) > 0);
const wide = new Uint8Array(4096);
console.log(ptr(new DataView(wide.buffer, 2)) - ptr(wide), ptr(wide.buffer) === ptr(wide));
console.log(read.u8(p), read.u8(p, 15), read.i8(p, 1), read.u16(p), read.i16(p, 2), read.u32(p), read.i32(p, 4), read.f32(p), read.f64(p), read.i64(p), read.u64(p, 8), read.ptr(p) === Number(read.u64(p)), read.intptr(p, 8));
const neg = new Int32Array([-1, -2]);
console.log(read.i32(ptr(neg)), read.u32(ptr(neg)), read.i8(ptr(neg)), read.u8(ptr(neg)), read.i64(ptr(neg)), read.u64(ptr(neg)), read.f32(ptr(new Float32Array([NaN]))), Object.is(read.f64(ptr(new Float64Array([-0]))), -0));
console.log(read.u8(BigInt(p)), read.u8(p, undefined), read.u8(p, null), read.u8(p, -0), read.u8(p + 3, -2), read.u8(p, 2.7));
const ab = toArrayBuffer(p, 0, 16);
console.log(ab instanceof ArrayBuffer, ab.byteLength, new Uint8Array(ab)[3]);
new Uint8Array(ab)[0] = 99;
console.log(bytes[0], toArrayBuffer(p, 2, 4).byteLength, new Uint8Array(toArrayBuffer(p, 2, 4))[0], toArrayBuffer(BigInt(p), 1, 1).byteLength);
const b = toBuffer(p, 2, 4);
console.log(b instanceof Buffer, b.constructor.name, b.length, b[0], b.byteOffset, b.buffer.byteLength, b.toString("hex"));
const text = new TextEncoder().encode("hello\0world\0");
const tp = ptr(text);
console.log(toArrayBuffer(tp).byteLength, toBuffer(tp, 6).toString(), toArrayBuffer(tp, 6, undefined).byteLength);
console.log(JSON.stringify(new CString(tp)), JSON.stringify(new CString(tp, 6)), JSON.stringify(new CString(tp, 1, 3)), JSON.stringify(CString(tp, 0, 2.5)), JSON.stringify(new CString(BigInt(tp))));
const latin = new Uint8Array([0x63, 0xe9, 0x41, 0]);
console.log(JSON.stringify(new CString(ptr(latin))), JSON.stringify(new CString(ptr(latin), 0, 2)), JSON.stringify(String(new CString(ptr(new TextEncoder().encode("h\u00e9\u{1F600}\0"))))));
console.log(JSON.stringify(new CString(0)), JSON.stringify(new CString(null)), JSON.stringify(new CString(tp, 0)), typeof new CString(tp));
const raw = s.make_buf(32);
const viewOf = toArrayBuffer(raw, 0, 32);
console.log(new Uint8Array(viewOf)[31], read.u8(raw, 7));
s.fill_bytes(raw, 32, 7);
console.log(new Uint8Array(viewOf)[5]);
s.free_buf(raw);
const owned = s.make_buf(64);
let withFinalizer = toArrayBuffer(owned, 0, 64, s.dealloc_ptr());
console.log(withFinalizer.byteLength, new Uint8Array(withFinalizer)[63], s.freed_count());
withFinalizer = null;
for (let i = 0; i < 50 && s.freed_count() === 0; i++) {
  (globalThis.Bun?.gc ?? globalThis.gc)?.(true);
  await new Promise(resolve => setTimeout(resolve, 1));
}
console.log("finalizers ran", s.freed_count() <= 1);
