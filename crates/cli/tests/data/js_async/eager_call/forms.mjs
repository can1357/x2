// RUN: %tiers %s
// RUN: --jit=on --jit-hotloop=4 --gc-verify %s
// Every call form that starts a JS async function binds its receiver and arguments as the
// native call does, runs the body up to its first await before the caller goes on, and
// gives a distinct promise, in each tier.
const log = [];
class C {
  #v = 7;
  async #p(a, b) { log.push(`p${this.#v},${a},${b}`); await null; log.push(`q${a}`); return a; }
  async m(a, b = 5, ...rest) { log.push(`m${this.#v},${a},${b},${rest.length}`); return this.#p(a, b); }
  static async s(x) { if (x > 2) throw new Error(`boom${x}`); return this === C; }
  async thrower() { throw new TypeError("t"); }
  run(i) { return this.#p(i); }
}
const o = { k: 3, async f(x) { return this.k + x; }, g: async (x) => x * 2 };
const key = "f";
const c = new C();
const out = [];
for (let i = 0; i < 120; i++) {
  log.length = 0;
  const ps = [c.m(i), c.m(i, 1, 2, 3), C.s(i % 4).catch((e) => e.message), c.run(i), o[key](i), o.g(i),
    c.thrower().catch((e) => e.name)];
  log.push("sync");
  const r = await Promise.all(ps);
  if (i % 59 === 0) out.push(JSON.stringify(r), new Set(ps).size, log.join(" "));
}
// STDOUT: [0,0,true,0,3,0,"TypeError"]
// STDOUT: 7
// STDOUT: m7,0,5,0 p7,0,5 m7,0,1,2 p7,0,1 p7,0,undefined sync q0 q0 q0
// STDOUT: [59,59,"boom3",59,62,118,"TypeError"]
// STDOUT: 7
// STDOUT: m7,59,5,0 p7,59,5 m7,59,1,2 p7,59,1 p7,59,undefined sync q59 q59 q59
// STDOUT: [118,118,true,118,121,236,"TypeError"]
// STDOUT: 7
// STDOUT: m7,118,5,0 p7,118,5 m7,118,1,2 p7,118,1 p7,118,undefined sync q118 q118 q118
console.log(out.join("\n"));
