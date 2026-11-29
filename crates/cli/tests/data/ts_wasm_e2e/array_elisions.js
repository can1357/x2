// RUN: --jit=off --baseline=off %s
// RUN: --baseline=always %s
// RUN: --jit=on --jit-hotloop=3 %s
// STDOUT: array_elisions.out

function check(ok, label) { if (!ok) throw new Error(label); }
const a = [,undefined,,];
check(a.length === 3 && Object.keys(a).join() === "1", "literal elisions");
check(a.hasOwnProperty(1) && !a.hasOwnProperty(2), "undefined is present");
check(Object.hasOwn(a,"length") && !a.propertyIsEnumerable("length"), "length descriptor");
check(Object.getOwnPropertyNames(a).join() === "1,length", "own names");
check(!(0 in a) && a[0] === undefined, "missing");
Array.prototype[0] = "array";
Object.prototype[2] = undefined;
Object.prototype[8] = 81;
check(a[0] === "array" && (0 in a) && !Object.hasOwn(a,0), "array prototype");
check(a[2] === undefined && (2 in a) && !Object.hasOwn(a,2), "inherited undefined");
check(a[8] === 81 && (8 in a) && a.length === 3, "prototype past length");
const b = [,...a,,];
check(b.length === 5 && Object.keys(b).join() === "1,2,3" && b[1] === "array", "spread densifies only source");
let keys = "";
for (const k in a) keys += k + ",";
check(keys === "1,0,2,8,", "enumerate own and inherited once: " + keys);
a[0] = undefined;
check(a[0] === undefined && Object.hasOwn(a,0), "shadow with own undefined");
delete a[0];
check(a[0] === "array" && a.length === 3 && !Object.hasOwn(a,0), "delete reveals prototype");
a.length = 1;
a[5] = "tail";
check(a.length === 6 && Object.keys(a).join() === "5" && !(1 in a), "truncate and gap growth");
delete Array.prototype[0];
delete Object.prototype[2];
delete Object.prototype[8];
const c = Array(3);
const copied = Array.from(c, (v, i) => {
    if (i === 0) { c[2] = "later"; c[3] = "new"; }
    return v;
});
check(Object.keys(copied).join() === "0,1,2,3" && copied[2] === "later" && copied[3] === "new", "live Array.from");
function snapshot() {
    let x = [7];
    x = [, ...x, ,];
    return x.length === 3 && x[1] === 7 && !(2 in x);
}
check(snapshot(), "spread reads old target");
console.log("sparse indices ok");
