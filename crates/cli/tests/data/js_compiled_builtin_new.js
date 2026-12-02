// RUN: %tiers %s
// STDOUT: 2420876 trueobject
// `new` of builtin classes: maps, sets, typed arrays and regular expressions constructed at
// one site, a site whose class changes, a subclass, and the classes the plan leaves alone.
class M2 extends Map { get size2() { return this.size * 2; } }
let n = 0, text = "";
let Ctor = Map;
function step(i) {
  const m = new Map([[i, i + 1]]);
  n += m.get(i);
  const s = new Set([i, i, i + 1]);
  n += s.size;
  const u = new Uint8Array(4);
  u[1] = i;
  n += u[1] + u.length;
  const f = new Float64Array([i, 0.5]);
  n += f[1];
  const re = new RegExp("a+" + (i & 1 ? "b" : ""), "g");
  if (re.test("xaab")) n++;
  const c = new Ctor();
  n += c instanceof Map ? 1 : 2;
  if (i === 1500) Ctor = Set;
  n += new M2([[1, 2]]).size2;
  n += new Date(0).getTime();
  n += new String("ab").length;
  n += new Error("e").message.length;
  if (i === 2000) globalThis.Map = class extends M2 { get(k) { return 0; } };
}
for (let i = 0; i < 3000; i++) step(i);
text = String(new Map().constructor === Map) + typeof new WeakMap();
console.log(n, text);
