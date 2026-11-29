// RUN: --gc-verify %s
// STDOUT: typed_arrays.out

import { set_threshold as $__x2_gc } from "py:gc";
$__x2_gc(1);

function check(cond, label) { if (!cond) throw new Error(label); }
const signed = new Int8Array([255, -130, 2.9]);
check(signed.length === 3 && signed[0] === -1 && signed[1] === 126 && signed[2] === 2, "signed 8");
check(new Int16Array([65535])[0] === -1 && new Uint16Array([-1])[0] === 65535, "16 bit");
check(new Int32Array([2147483648])[0] === -2147483648 && new Uint32Array([-1])[0] === 4294967295, "32 bit");
const a = new Uint8Array({length: 2.9, 0: "258", 1: true});
check(a.byteLength === 2 && a.byteOffset === 0 && a.BYTES_PER_ELEMENT === 1, "metadata");
check(Int16Array.BYTES_PER_ELEMENT === 2 && Float32Array.prototype.BYTES_PER_ELEMENT === 4, "static widths");
check(a instanceof Uint8Array && a.constructor === Uint8Array && a.length === 2 && a[0] === 2 && a[1] === 1, "array-like");
const copy = new Uint8Array(a);
const widened = new Uint16Array(a);
a[0] = 4;
check(copy[0] === 2 && widened[0] === 2 && [...a].join() === "4,1", "copies and iteration");
const clamp = new Uint8ClampedArray([-1, 0.5, 1.5, 2.5, 3.5, 255.9, NaN, Infinity]);
check([...clamp].join() === "0,0,2,2,4,255,0,255", "clamp ties to even");
const f32 = new Float32Array([16777217, -0, NaN, Infinity]);
const f64 = new Float64Array(f32);
check(f32[0] === 16777216 && 1 / f32[1] === -Infinity && f32[2] !== f32[2], "float32");
check(f64.byteLength === 32 && f64[0] === 16777216 && f64[3] === Infinity, "float64");
const sparse = [4, ,];
Array.prototype[1] = 71;
check(new Float64Array(sparse)[1] === 71, "inherited array element");
delete Array.prototype[1];
const sparseFloat = new Float64Array(sparse);
check(sparseFloat[1] !== sparseFloat[1], "array hole converts from undefined");
let coerced = 0;
const value = {valueOf() { ++coerced; return 257; }};
a[-1] = value;
a[1.5] = value;
a["-0"] = value;
a[2] = value;
a["1e-7"] = value;
a[-0] = value;
check(coerced === 6 && a[0] === 1 && a[2] === undefined && a["-0"] === undefined && a[1.5] === undefined, "integer exotic indices");
a["01"] = value;
a["1.0"] = 5;
check(a["01"] === value && a["1.0"] === 5 && coerced === 6, "ordinary property spellings");
check((1 in a) && !("2" in a) && Object.keys(a).join() === "0,1,01,1.0", "own keys");
check(delete a["2"] && !(delete a[1]) && delete a["01"] && !("01" in a), "deletion");
check(new Uint8Array("3").length === 3 && new Uint8Array(-0.9).length === 0, "ToIndex");
let badLength = false, needsNew = false, rejectsBigInt = false;
try { new Uint8Array(-1); } catch (e) { badLength = e instanceof RangeError; }
check(badLength, "negative length throws RangeError");
try { Uint8Array(1); } catch (e) { needsNew = e instanceof TypeError; }
check(needsNew, "calling without new throws TypeError");
const big = 18446744073709551617n;
try { a[100] = big; } catch (e) { rejectsBigInt = e instanceof TypeError; }
check(rejectsBigInt, "out-of-bounds Number TypedArray store rejects BigInt");
console.log("typed arrays ok");
