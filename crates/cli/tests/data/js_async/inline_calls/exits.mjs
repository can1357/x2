// RUN: %tiers %s
// RUN: --jit=on --jit-hotloop=4 --gc-verify %s
// RUN: --jit-stress --jit-hotloop=3 %s
// STDOUT-FILE: exits.stdout
// Exits at every point of async bodies a trace runs inline: before the first await, at the
// await (a thenable, a subclass, a primitive), in a nested inline call, on a throw, on a
// return the trace cannot settle, and in a plain function called from a body. Each line of
// output holds the results and the order of the synchronous part, the microtasks and the
// continuations.
const log = [];
class Sub extends Promise {}
function bump(o, x) { o.n += x; return o.n; }
async function plain(x, y) { return y === undefined ? x : x + y; }
class K {
  #sum = 0;
  box = { n: 0 };
  async #leaf(x, mode) {
    if (mode === 1) throw new RangeError("leaf" + x);
    if (mode === 2) return { then(res) { log.push("then"); res(x * 100); } };
    if (mode === 3) return Promise.resolve(x + 0.5);
    if (mode === 4) { await null; log.push("L4"); return -x; }
    if (mode === 5) { await { then(res) { log.push("T5"); res(7); } }; return x * 7; }
    if (mode === 6) { const v = await new Sub((r) => r(3)); return x + v; }
    if (mode === 7) { try { throw new Error("in"); } catch (e) { await 0; return e.message + x; } }
    this.#sum += x;
    return bump(this.box, 1) + this.#sum;
  }
  async #mid(x, mode) {
    let v;
    try { v = await this.#leaf(x, mode); } catch (e) { v = "caught:" + e.message; }
    log.push("M");
    return typeof x + "/" + v;
  }
  async #top(x, mode) {
    const r = await this.#mid(x, mode);
    log.push("T");
    if (mode === 8) throw new TypeError("top" + r);
    return r + "!" + (await plain(1)) + (await this.pub(2, 3, 4));
  }
  async pub(a, b) { return a + b; }
  // An exit with a wide int and a sunk object live in bodies whose coroutines the trace
  // had not made.
  async #wide(i, flip) {
    const w = ((i % 30) + 1) * 140737488355328;
    const o = { a: i, w };
    if (flip) return String(o.a + o.w);
    return o.w - w + i;
  }
  async #wmid(i, flip) { const v = await this.#wide(i, flip); return flip ? v + "#" : v; }
  wrun(i, flip) { return this.#wmid(i, flip); }
  run(x, mode) { return this.#top(x, mode); }
}
const k = new K();
const out = [];
async function driver() {
  for (let i = 0; i < 460; i++) {
    const mode = i < 300 ? 0 : i % 10;
    const x = i < 380 ? i % 50 : i % 3 === 0 ? i + 0.5 : i % 3 === 1 ? String(i) : i;
    log.length = 0;
    log.push("s");
    const p = k.run(x, mode);
    log.push("e");
    Promise.resolve().then(() => log.push("m1")).then(() => log.push("m2")).then(() => log.push("m3"));
    const r = await p.catch((e) => "rej:" + e.message);
    if (i >= 296) out.push(`${i}:${mode}:${r}:${log.join("")}`);
  }
  // Bursts from a plain function: every body runs to its first await before the caller goes
  // on, and the paths that leave the first trace get traces of their own.
  for (let round = 0; round < 120; round++) {
    const rs = await Promise.all(burst(round));
    if (round % 29 === 0 || round > 116) out.push(rs.join(","));
    const ws = await Promise.all(wburst(round));
    if (round % 41 === 0 || round > 117) out.push(ws.join(","));
  }
}
function wburst(round) {
  const ps = [];
  for (let j = 0; j < 30; j++) ps.push(k.wrun(j + round, round > 80 && j % 6 === 1));
  return ps;
}
function burst(round) {
  const ps = [];
  for (let j = 0; j < 30; j++) {
    const x = round > 30 && j % 7 === 3 ? j + 0.25 : round > 50 && j % 11 === 5 ? "s" + j : j;
    const mode = round > 70 ? j % 10 : round > 20 && j % 5 === 2 ? 4 : 0;
    ps.push(k.run(x, mode).catch((e) => "rej:" + e.message));
  }
  return ps;
}
await driver();
console.log(out.join("\n"));
