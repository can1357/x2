// RUN: %tiers %s
// RUN: --jit=on --baseline=on %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 --deopt-stress %s
// RUN: --jit=on --baseline=always --jit-hotloop=3 %s
// STDOUT-FILE: js_promise_resolving_functions.out
// Resolving functions and Promise statics: the order of `then` reads and calls, identity
// and shape of the functions, first-call-wins, thenables, subclasses and patched `then`.
const log = [];
const note = (s) => log.push(s);
const tick = () => new Promise((r) => setTimeout(r, 0));

function thenable(name, value, how = "resolve") {
  return {
    get then() {
      note(`${name}: get then`);
      return function (resolve, reject) {
        note(`${name}: then called ${typeof resolve} ${typeof reject} ${resolve.length} ${reject.length} ${JSON.stringify(resolve.name)}`);
        if (how === "throw") throw new Error(`${name} threw`);
        if (how === "twice") { resolve(value); resolve("second"); reject(new Error("late")); return; }
        if (how === "reject") { reject(value); resolve("late"); return; }
        if (how === "after-throw") { resolve(value); throw new Error("ignored"); }
        resolve(value);
      };
    },
  };
}

async function shapes() {
  const w = Promise.withResolvers();
  note(`keys ${Object.keys(w)} ${Object.getPrototypeOf(w) === Object.prototype}`);
  note(`resolve ${typeof w.resolve} length=${w.resolve.length} name=${JSON.stringify(w.resolve.name)} ` +
    `same=${w.resolve === w.resolve} differs=${w.resolve !== w.reject} proto=${Object.getPrototypeOf(w.resolve) === Function.prototype}`);
  note(`reject length=${w.reject.length} name=${JSON.stringify(w.reject.name)} own=${Object.getOwnPropertyNames(w.reject).sort()}`);
  const { resolve, reject } = w;
  note(`returns ${resolve(1)} ${resolve(2)} ${reject(new Error("x"))} ${resolve.call(null, 3)}`);
  note(`first wins ${await w.promise}`);
  let captured;
  const p = new Promise((res, rej) => { captured = [res, rej]; });
  note(`executor fns ${captured[0] !== captured[1]} ${captured[0].length} ${captured[1].length} ${JSON.stringify(captured[1].name)}`);
  captured[1]("no"); captured[0]("yes"); captured[1]("again");
  note(`reject wins ${await p.catch((e) => "caught " + e)}`);
  const x = Promise.withResolvers(), y = Promise.withResolvers();
  note(`pairs differ ${x.resolve !== y.resolve} ${x.promise !== y.promise}`);
  x.resolve.tag = "expando"; note(`expando ${x.resolve.tag} ${Object.isExtensible(x.resolve)}`);
  x.resolve(); y.reject(undefined);
  note(`undefined outcomes ${await x.promise} ${await y.promise.catch((e) => "rejected " + e)}`);
}

async function selfAndThenables() {
  const w = Promise.withResolvers();
  w.resolve(w.promise);
  note(`self ${await w.promise.catch((e) => e.constructor.name)}`);
  for (const how of ["resolve", "twice", "reject", "throw", "after-throw"]) {
    const d = Promise.withResolvers();
    d.resolve(thenable(how, how === "reject" ? "reason" : "value-" + how, how));
    d.resolve("ignored"); d.reject("ignored");
    note(`${how}: sync done`);
    note(`${how}: ${await d.promise.then((v) => "fulfilled " + v, (e) => "rejected " + (e.message ?? e))}`);
  }
  const nested = Promise.withResolvers();
  nested.resolve(thenable("outer", thenable("inner", 42)));
  note(`nested ${await nested.promise}`);
  const viaResolve = Promise.resolve(thenable("static", "s"));
  note("static: sync done");
  note(`static ${await viaResolve}`);
  const order = [];
  Promise.resolve().then(() => order.push("job1"));
  Promise.resolve(thenable("ordered", 1)).then(() => order.push("thenable"));
  Promise.resolve().then(() => order.push("job2")).then(() => order.push("job3")).then(() => order.push("job4"));
  await tick();
  note(`order ${order}`);
}

async function plainValues() {
  const o = { a: 1 };
  const p = Promise.resolve(o), q = Promise.resolve(p);
  note(`resolve identity ${p === q} ${(await p) === o} ${await Promise.resolve(5)} ${await Promise.resolve()} ${await Promise.resolve(null)}`);
  Object.prototype.then = function (resolve) { note("Object.prototype.then"); delete Object.prototype.then; resolve("hijacked"); };
  note(`inherited then ${await Promise.resolve({ b: 2 })}`);
  note(`after delete ${JSON.stringify(await Promise.resolve({ b: 2 }))}`);
  const withThen = { then: 5 };
  note(`non-callable then ${(await Promise.resolve(withThen)) === withThen}`);
  const proto = { then(r) { r("from proto"); } };
  note(`proto then ${await Promise.resolve(Object.create(proto))}`);
  Number.prototype.then = function (r) { note("Number.prototype.then"); r("never"); };
  note(`primitive ${await Promise.resolve(7)}`);
  delete Number.prototype.then;
  const fn = () => {}; fn.then = (r) => r("function thenable");
  note(`function ${await Promise.resolve(fn)} ${await Promise.resolve(Symbol.for("s")).then(String)}`);
}

async function subclasses() {
  class Tracked extends Promise {
    constructor(executor) { note("Tracked constructor"); super(executor); }
    then(a, b) { note("Tracked.then"); return super.then(a, b); }
  }
  const t = Tracked.resolve(1);
  note(`subclass ${t instanceof Tracked} ${Tracked.resolve(t) === t} ${Promise.resolve(t) === t}`);
  note(`subclass value ${await t}`);
  const w = Tracked.withResolvers();
  note(`subclass withResolvers ${w.promise instanceof Tracked} ${typeof w.resolve}`);
  w.resolve("tw"); note(`subclass settled ${await w.promise}`);
  note(`race ${await Tracked.race([new Promise(() => {}), t, 3])}`);
}

async function races() {
  const originalThen = Promise.prototype.then;
  const pending = new Promise(() => {});
  note(`race values ${await Promise.race([pending, 1, Promise.resolve(2)])} ${await Promise.race([Promise.resolve("a"), "b"])}`);
  let settled = "pending";
  Promise.race([]).then(() => { settled = "fulfilled"; }, () => { settled = "rejected"; });
  await tick();
  note(`race empty ${settled}`);
  note(`race thenable ${await Promise.race([thenable("raced", "tv"), pending])}`);
  note(`race reject ${await Promise.race([Promise.reject(new Error("r1")), 1]).catch((e) => e.message)}`);
  let thens = 0;
  Promise.prototype.then = function (a, b) { thens++; return originalThen.call(this, a, b); };
  const w = Promise.withResolvers();
  const raced = Promise.race([pending, w.promise, 5]);
  const viaResolve = Promise.resolve(w.promise);
  Promise.prototype.then = originalThen;
  note(`patched then calls ${thens} ${viaResolve === w.promise}`);
  w.resolve("late"); note(`patched race ${await raced}`);
  const own = Promise.resolve("own"); own.then = function (a) { note("own then"); return originalThen.call(this, (v) => a(v + "!")); };
  note(`own then ${await Promise.race([own])} ${await Promise.resolve(own)}`);
  try { await Promise.race(5); } catch (e) { note(`race non-iterable ${e instanceof TypeError}`); }
  function* gen() { yield 1; yield 2; }
  note(`race generator ${await Promise.race(gen())} ${await Promise.race(new Set(["s"]))} ${await Promise.race("xy")}`);
}

async function unhandled() {
  const seen = [];
  const onUnhandled = (reason) => seen.push(String(reason && reason.message || reason));
  process.on("unhandledRejection", onUnhandled);
  const a = Promise.withResolvers(); a.reject(new Error("unhandled-a"));
  const b = Promise.withResolvers(); b.reject(new Error("handled-b")); b.promise.catch(() => {});
  const c = Promise.withResolvers(); c.resolve(Promise.reject(new Error("unhandled-c")));
  const d = Promise.withResolvers(); d.reject(new Error("first")); d.reject(new Error("second")); d.promise.catch(() => {});
  new Promise((_, reject) => { reject(new Error("unhandled-e")); reject(new Error("never")); });
  Promise.race([Promise.reject(new Error("handled-by-race"))]).catch(() => {});
  await tick(); await tick();
  process.off("unhandledRejection", onUnhandled);
  note(`unhandled ${seen.sort()}`);
}

(async () => {
  for (const part of [shapes, selfAndThenables, plainValues, subclasses, races, unhandled]) {
    note(`-- ${part.name}`);
    try { await part(); } catch (e) { note(`FAILED ${part.name}: ${e && e.stack || e}`); }
  }
  // The same paths hot: every round must agree with the first.
  const rounds = new Map();
  for (let i = 0; i < 300; i++) {
    const before = log.length;
    const w = Promise.withResolvers();
    const r = Promise.race([Promise.resolve(i % 2), w.promise]);
    w.resolve(i % 3 === 0 ? thenable("hot", "t") : "plain"); w.resolve("again"); w.reject("no");
    const out = `${await r} ${await w.promise} ${await Promise.resolve({ v: i % 2 }).then((o) => o.v)} ${log.length - before}`;
    log.length = before;
    rounds.set(out, (rounds.get(out) ?? 0) + 1);
  }
  note(`hot ${[...rounds].map(([k, n]) => `${k} x${n}`).join(" | ")}`);
  console.log(log.join("\n"));
})();
