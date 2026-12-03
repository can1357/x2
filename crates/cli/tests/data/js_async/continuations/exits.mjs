// RUN: %tiers %s
// RUN: --jit=on --jit-hotloop=4 --gc-verify %s
// RUN: --jit-stress --jit-hotloop=3 %s
// RUN: --deopt-stress %s
// STDOUT-FILE: exits.stdout
// Exits at every point of a trace that starts where a job resumes an async function: right
// after the resume (the awaited value changes type), inside an async callee the continuation
// runs inline (before its await, at its await, at its return), at the function's own next
// await (a thenable instead of a promise), at its return (an object, a promise), and on a
// throw, caught and uncaught. The output holds the results and the order in which the
// jobs' continuations ran.
const log = [];
let order = 0;
const note = (tag, v) => { if (log.length < 4000) log.push(`${tag}:${v}`); order = (order * 31 + tag.length + (typeof v === "number" ? v : 7)) % 1000003; };
const thenable = (v) => ({ then(ok) { note("then", v); ok(v); } });
class K {
  #bias = 3;
  // Returns without suspending, suspends once, or leaves by a throw.
  async #leaf(x, mode) {
    if (mode === 3) note("leaf-pre", x);
    if (mode === 4) return { boxed: x };
    if (mode === 5) throw new RangeError("leaf " + x);
    if ((x & 3) === 0 || mode === 6) {
      const got = await (mode === 6 ? thenable(x + 1) : x + 1);
      if (mode === 7) note("leaf-post", got);
      return got + this.#bias;
    }
    return x + this.#bias;
  }
  async work(x, mode, source) {
    // The first resume point: `got` is a number until a mode sends something else.
    const got = await source;
    let acc = got + x;
    if (mode === 1) note("resumed", typeof got);
    const a = await this.#leaf(x, mode);
    acc += typeof a === "number" ? a : a.boxed * 2;
    try {
      if (mode === 8) throw new TypeError("caught " + x);
      acc += await this.#leaf(acc & 7, mode === 9 ? 5 : 0);
    } catch (e) {
      note("caught", e.message);
      acc = -acc;
    }
    // The root's own next await: a promise, a primitive, or a thenable.
    const tail = await (mode === 10 ? thenable(acc) : mode === 11 ? acc : Promise.resolve(acc));
    if (mode === 12) throw new Error("thrown " + x);
    if (mode === 13) return { boxed: tail };
    if (mode === 14) return Promise.resolve(tail + 1);
    if (mode === 15) return thenable(tail + 2);
    return tail;
  }
}
const k = new K();
async function burst(round, width) {
  const jobs = [];
  for (let i = 0; i < width; i++) {
    // Every 97th round uses a rare mode in one lane; the rest stay on the hot path.
    const rare = round % 97 === 96 && i === round % width;
    const mode = rare ? 1 + ((round / 97) | 0) % 15 : 0;
    const source = mode === 2 ? "s" + i : i === 5 && round % 211 === 210 ? Promise.resolve(1.5) : Promise.resolve(i);
    jobs.push(k.work(round + i, mode, source).then(
      (v) => { note("ok", typeof v === "object" ? v.boxed : v); return typeof v === "object" ? v.boxed : v; },
      (e) => { note("err", e.message); return -1; }));
  }
  return Promise.all(jobs);
}
let total = 0;
for (let round = 0; round < 3000; round++) {
  const values = await burst(round, 8);
  for (const v of values) total = (total + (typeof v === "number" ? v : v.length)) % 1000000007;
}
console.log(total, order, log.length);
const rare = log.filter((line) => !line.startsWith("ok:"));
console.log(rare.join("\n"));
console.log(log.slice(-40).join(" "));
