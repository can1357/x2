// The shapes of bun:ffi's objects: exports, names, lengths, descriptors and prototypes.
import * as ffi from "bun:ffi";
const { dlopen, linkSymbols, CFunction, JSCallback, CString, ptr, read, toArrayBuffer, toBuffer, native, viewSource, FFIType, suffix } = ffi;
const lib = process.env.FFI_FIXTURE;
const describe = (o, k) => JSON.stringify(Object.getOwnPropertyDescriptor(o, k), (key, v) => (typeof v === "function" ? "fn:" + v.name + "/" + v.length : typeof v === "number" && key === "value" && v > 4096 ? "address" : v));
console.log(Object.keys(ffi).sort().join(), Object.keys(ffi.default).join());
console.log(suffix, FFIType.cstring, FFIType.int, FFIType["void*"], FFIType.buffer_bytelength, Object.keys(FFIType).length);
for (const f of [ptr, toArrayBuffer, toBuffer, viewSource, dlopen, linkSymbols, CFunction, ffi.cc, CString, JSCallback, read.u8, read.i64, native.dlopen, native.callback]) console.log(f.name, f.length);
console.log(Object.getOwnPropertyNames(read).sort().join(), Object.keys(native).join(), native.dlopen === dlopen);
try { native.callback(); } catch (e) { console.log(e.name, e.message); }
const l = dlopen(lib, { add_i32: { args: ["i32", "i32"], returns: "i32" }, get_counter: { returns: "i32" } });
const proto = Object.getPrototypeOf(l);
console.log(Object.getOwnPropertyNames(l).join(), Object.keys(l).join(), Object.getOwnPropertyNames(proto).join(), Object.getPrototypeOf(proto) === Object.prototype);
console.log(Object.prototype.toString.call(l), String(Object.getOwnPropertySymbols(proto).map(String)), describe(proto, "symbols"), describe(proto, "close"), describe(l, "close"));
console.log(l.close.name, l.close.length, l.symbols === l.symbols, Object.keys(l.symbols).join(), Object.getPrototypeOf(l.symbols) === Object.prototype, describe(l.symbols, "add_i32"));
const s = l.symbols.add_i32;
console.log(Object.getOwnPropertyNames(s).join(), s.name, s.length, typeof s.ptr, s.native === s, describe(s, "ptr"), describe(s, "native"), describe(s, "name"), describe(s, "length"));
console.log(String(s).replace(/\s+/g, " "), typeof s, s instanceof Function);
try { proto.close.call({}); } catch (e) { console.log("close bad this:", e.name, e.message); }
try { Object.getOwnPropertyDescriptor(proto, "symbols").get.call({}); } catch (e) { console.log("symbols bad this:", e.name, e.message); }
const cb = new JSCallback(a => a, { args: ["i32"], returns: "i32" });
console.log(Object.getOwnPropertyNames(cb).join(), Object.getPrototypeOf(cb) === JSCallback.prototype, Object.getOwnPropertyNames(JSCallback.prototype).join(), String(Object.getOwnPropertySymbols(JSCallback.prototype).map(String)), typeof cb);
console.log(describe(cb, "ptr"), describe(cb, "threadsafe"), +cb === cb.ptr, `${cb}` === String(cb.ptr), cb instanceof JSCallback);
cb.close();
cb.close();
console.log(cb.ptr, +cb, `${cb}`);
try { JSCallback.prototype.close.call({}); } catch (e) { console.log(e.name, e.message); }
const cf = new CFunction({ ptr: s.ptr, args: ["i32", "i32"], returns: "i32" });
console.log(cf(2, 3), cf.name, cf.length, Object.getOwnPropertyNames(cf).join(), cf.native === cf, cf.ptr === s.ptr, cf.close.name, cf.close.length, describe(cf, "close"));
cf.close();
console.log(cf(4, 5), CFunction({ ptr: s.ptr, args: [] }).name);
const ls = linkSymbols({ a: { ptr: s.ptr, args: ["i32", "i32"], returns: "i32" }, 0: { ptr: s.ptr, args: ["i32", "i32"], returns: "i32" } });
console.log(Object.getPrototypeOf(ls) === proto, Object.getOwnPropertyNames(ls).join(), Object.keys(ls.symbols).join(), ls.symbols.a.name, ls.symbols.a(1, 1), ls.symbols[0](2, 2), ls.symbols["0"].name);
ls.close();
console.log(typeof CString, Object.getOwnPropertyNames(CString).join(), CString.prototype, typeof new CString(ptr(new Uint8Array([65, 0]))));
const str = new CString(ptr(new Uint8Array([65, 66, 0])));
console.log(JSON.stringify(str), str instanceof CString, typeof str, JSON.stringify(CString(0)), JSON.stringify(new CString()));
console.log(typeof viewSource({ a: { args: ["i32"], returns: "f64" } })[0], viewSource({ a: {}, b: {} }).length, typeof viewSource({ args: ["ptr"], returns: "bool" }, true));
l.close();
