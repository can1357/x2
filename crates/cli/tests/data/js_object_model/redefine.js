// RUN: --jit=off --baseline=off %s
// RUN: --baseline=always %s
// RUN: --jit=on --jit-hotloop=4 %s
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
// STDOUT: 1,1,1,1,1,1,1,1,1,1,7,7,7,7,7,7,7,7,7,7,9,9,9,9,9,9,9,9,9,9,threw,threw,threw,threw,threw,threw,threw,threw,threw,threw
console.log(out.join(","));
out = [];
for (let i = 0; i < 40; i++) {
  if (i === 15) Object.defineProperty(A.prototype, "g", { value: 5, writable: true });
  if (i === 25) Object.defineProperty(A.prototype, "g", { value: 6, writable: false });
  try { a.g = 100 + i; } catch (e) { out.push("T"); }
  out.push(a.g);
  if (i === 30) delete a.g;
}
// STDOUT: T,2,T,2,T,2,T,2,T,2,T,2,T,2,T,2,T,2,T,2,T,2,T,2,T,2,T,2,T,2,115,116,117,118,119,120,121,122,123,124,125,126,127,128,129,130,T,6,T,6,T,6,T,6,T,6,T,6,T,6,T,6,T,6
console.log(out.join(","));
class B { static s() { return "s"; } }
out = [];
for (let i = 0; i < 30; i++) {
  if (i === 10) B.s = () => "t";
  if (i === 20) Object.defineProperty(B, "s", { get() { return () => "u"; } });
  out.push(B.s());
}
// STDOUT: s,s,s,s,s,s,s,s,s,s,t,t,t,t,t,t,t,t,t,t,u,u,u,u,u,u,u,u,u,u
console.log(out.join(","));
function f() {}
out = [];
for (let i = 0; i < 30; i++) {
  if (i === 10) f.call = () => "own";
  if (i === 20) delete f.call;
  out.push(String(f.call(null)));
}
// STDOUT: undefined,undefined,undefined,undefined,undefined,undefined,undefined,undefined,undefined,undefined,own,own,own,own,own,own,own,own,own,own,undefined,undefined,undefined,undefined,undefined,undefined,undefined,undefined,undefined,undefined
console.log(out.join(","));
