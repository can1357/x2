// RUN: --jit=off --baseline=off %s
// RUN: --baseline=always %s
// RUN: --jit=on --jit-hotloop=4 %s
// STDOUT: redefine.out
// hot loops: method read then redefinition mid-loop
class A { m() { return 1; } get g() { return 2; } }
const a = new A();
let out = [];
for (let i = 0; i < 40; i++) {
  if (i === 10) Object.defineProperty(A.prototype, "m", { get() { return () => 7; } });
  if (i === 20) Object.defineProperty(A.prototype, "m", { value: () => 9, writable: false });
  if (i === 30) delete A.prototype.m;
  let r;
  try { r = a.m(); } catch (e) { r = "threw"; }
  out.push(r);
}
console.log(out.join(","));
out = [];
for (let i = 0; i < 40; i++) {
  if (i === 15) Object.defineProperty(A.prototype, "g", { value: 5, writable: true });
  if (i === 25) Object.defineProperty(A.prototype, "g", { value: 6, writable: false });
  try { a.g = 100 + i; } catch (e) { out.push("T"); }
  out.push(a.g);
  if (i === 30) delete a.g;
}
console.log(out.join(","));
class B { static s() { return "s"; } }
out = [];
for (let i = 0; i < 30; i++) {
  if (i === 10) B.s = () => "t";
  if (i === 20) Object.defineProperty(B, "s", { get() { return () => "u"; } });
  out.push(B.s());
}
console.log(out.join(","));
function f() {}
out = [];
for (let i = 0; i < 30; i++) {
  if (i === 10) f.call = () => "own";
  if (i === 20) delete f.call;
  out.push(String(f.call(null)));
}
console.log(out.join(","));
